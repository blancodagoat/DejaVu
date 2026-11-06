//! The VMAF v0.6.1 model: feature normalisation, the nu-SVR prediction and the output mapping.
//!
//! Ported from libvmaf v3.0.0:
//! - `libvmaf/src/read_json_model.c`: which `model_dict` keys are read. `slopes[0]` /
//!   `intercepts[0]` belong to the output, the rest to the features in `feature_names` order;
//!   `score_transform` is applied only when the JSON says `"enabled": true` (v0.6.1 does not,
//!   and the default flags don't force it on); `score_clip` is applied (no `disable_clip`).
//! - `libvmaf/src/predict.c` `vmaf_predict_score_at_index`: normalise each feature
//!   (`slope * x + intercept`), `svm_predict`, de-normalise (`(y - intercept) / slope`),
//!   transform, clip.
//! - `libvmaf/src/svm.cpp`: the libsvm text model (`svm_parse_model_from_buffer`), and
//!   `svm_predict_values` for nu-SVR with the RBF kernel (`Kernel::k_function`):
//!   `Σ coef_i · exp(-gamma · |x - sv_i|²) - rho`. A feature an SV leaves out counts as 0.
//!
//! The model file is `vmaf_v0.6.1.json` from the same tag, embedded byte for byte.

use std::sync::OnceLock;

/// The six VMAF v0.6.1 features of one frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Features {
    pub adm2: f64,
    pub motion2: f64,
    pub vif: [f64; 4],
}

/// A feature the model reads, in the model's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeatureName {
    Adm2,
    Motion2,
    VifScale(u8),
}

impl FeatureName {
    /// `VMAF_integer_feature_adm2_score`, `VMAF_feature_vif_scale0_score`, ...: libvmaf's
    /// integer and float extractors fill the same model slot.
    fn parse(name: &str) -> Result<FeatureName, String> {
        let short = name
            .strip_prefix("VMAF_integer_feature_")
            .or_else(|| name.strip_prefix("VMAF_feature_"))
            .and_then(|s| s.strip_suffix("_score"))
            .ok_or_else(|| format!("unknown feature {name}"))?;
        match short {
            "adm2" => Ok(FeatureName::Adm2),
            "motion2" => Ok(FeatureName::Motion2),
            "vif_scale0" => Ok(FeatureName::VifScale(0)),
            "vif_scale1" => Ok(FeatureName::VifScale(1)),
            "vif_scale2" => Ok(FeatureName::VifScale(2)),
            "vif_scale3" => Ok(FeatureName::VifScale(3)),
            _ => Err(format!("unknown feature {name}")),
        }
    }

    fn value(self, f: &Features) -> f64 {
        match self {
            FeatureName::Adm2 => f.adm2,
            FeatureName::Motion2 => f.motion2,
            FeatureName::VifScale(i) => f.vif[i as usize],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Norm {
    None,
    LinearRescale,
}

/// `score_transform`: the polynomial and the rectification. Knots are not supported (no
/// shipped v0.6.1 variant uses them); a model that enables them fails to parse.
#[derive(Clone, Copy, Debug, Default)]
struct Transform {
    p0: Option<f64>,
    p1: Option<f64>,
    p2: Option<f64>,
    out_lte_in: bool,
    out_gte_in: bool,
}

#[derive(Debug)]
pub struct Model {
    features: Vec<FeatureName>,
    norm: Norm,
    slope: f64,
    intercept: f64,
    feature_slope: Vec<f64>,
    feature_intercept: Vec<f64>,
    clip: Option<(f64, f64)>,
    transform: Option<Transform>,
    gamma: f64,
    rho: f64,
    sv_coef: Vec<f64>,
    /// Support vectors, dense, one value per feature (missing indices are 0).
    sv: Vec<Vec<f64>>,
}

static V061: OnceLock<Model> = OnceLock::new();

impl Model {
    /// The embedded `vmaf_v0.6.1.json`, parsed once. The file is fixed at build time and a unit
    /// test parses it, so the `expect` cannot fire in a build that passed its tests.
    pub fn v061() -> &'static Model {
        V061.get_or_init(|| {
            Model::parse(include_str!("vmaf_v0.6.1.json"))
                .expect("embedded vmaf_v0.6.1.json parses")
        })
    }

    /// The features the model reads, in order.
    pub fn features(&self) -> &[FeatureName] {
        &self.features
    }

    /// `total_sv` of the SVM.
    pub fn support_vectors(&self) -> usize {
        self.sv.len()
    }

    /// Parses a libvmaf JSON model (`model_dict` with a `LIBSVMNUSVR` RBF model).
    pub fn parse(json: &str) -> Result<Model, String> {
        let root: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let md = root.get("model_dict").ok_or("no model_dict")?;
        let model_type = md
            .get("model_type")
            .and_then(|v| v.as_str())
            .ok_or("no model_type")?;
        if model_type != "LIBSVMNUSVR" {
            return Err(format!("unsupported model_type {model_type}"));
        }
        let features = md
            .get("feature_names")
            .and_then(|v| v.as_array())
            .ok_or("no feature_names")?
            .iter()
            .map(|n| {
                n.as_str()
                    .ok_or_else(|| "feature name is not a string".to_string())
            })
            .map(|n| n.and_then(FeatureName::parse))
            .collect::<Result<Vec<_>, _>>()?;
        let nums = |key: &str| -> Result<Vec<f64>, String> {
            md.get(key)
                .and_then(|v| v.as_array())
                .ok_or_else(|| format!("no {key}"))?
                .iter()
                .map(|x| {
                    x.as_f64()
                        .ok_or_else(|| format!("{key} holds a non-number"))
                })
                .collect()
        };
        let norm = match md.get("norm_type").and_then(|v| v.as_str()) {
            Some("linear_rescale") => Norm::LinearRescale,
            Some("none") | None => Norm::None,
            Some(other) => return Err(format!("unsupported norm_type {other}")),
        };
        let (slope, intercept, feature_slope, feature_intercept) = if norm == Norm::LinearRescale {
            let (s, i) = (nums("slopes")?, nums("intercepts")?);
            if s.len() != features.len() + 1 || i.len() != features.len() + 1 {
                return Err("slopes/intercepts must hold one more value than feature_names".into());
            }
            (s[0], i[0], s[1..].to_vec(), i[1..].to_vec())
        } else {
            (
                1.0,
                0.0,
                vec![1.0; features.len()],
                vec![0.0; features.len()],
            )
        };
        let clip = match md.get("score_clip") {
            None => None,
            Some(_) => {
                let c = nums("score_clip")?;
                if c.len() != 2 {
                    return Err("score_clip must hold two numbers".into());
                }
                Some((c[0], c[1]))
            }
        };
        let transform = match md.get("score_transform") {
            None => None,
            Some(t) => parse_transform(t)?,
        };
        let svm = md.get("model").and_then(|v| v.as_str()).ok_or("no model")?;
        let (gamma, rho, sv_coef, sv) = parse_libsvm(svm, features.len())?;
        Ok(Model {
            features,
            norm,
            slope,
            intercept,
            feature_slope,
            feature_intercept,
            clip,
            transform,
            gamma,
            rho,
            sv_coef,
            sv,
        })
    }

    /// The VMAF score of one frame (`vmaf_predict_score_at_index`, default flags). Always in the
    /// clip range for a clipped model; a NaN input gives the clip's lower bound.
    pub fn predict(&self, f: &Features) -> f64 {
        let x: Vec<f64> = self
            .features
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let v = name.value(f);
                match self.norm {
                    Norm::LinearRescale => self.feature_slope[i] * v + self.feature_intercept[i],
                    Norm::None => v,
                }
            })
            .collect();
        let mut sum = 0.0f64;
        for (coef, sv) in self.sv_coef.iter().zip(&self.sv) {
            let mut d2 = 0.0f64;
            for (a, b) in x.iter().zip(sv) {
                let d = a - b;
                d2 += d * d;
            }
            sum += coef * (-self.gamma * d2).exp();
        }
        let mut y = sum - self.rho;
        if self.norm == Norm::LinearRescale {
            y = (y - self.intercept) / self.slope;
        }
        if let Some(t) = &self.transform {
            y = transform(t, y);
        }
        if let Some((lo, hi)) = self.clip {
            if y.is_nan() {
                return lo;
            }
            y = y.clamp(lo, hi);
        }
        y
    }
}

/// `parse_score_transform` (`read_json_model.c`): disabled unless `"enabled": true`.
fn parse_transform(t: &serde_json::Value) -> Result<Option<Transform>, String> {
    if t.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
        return Ok(None);
    }
    if t.get("knots").is_some_and(|k| !k.is_null()) {
        return Err("score_transform knots are not supported".into());
    }
    let p = |k: &str| t.get(k).and_then(|v| v.as_f64());
    let flag = |k: &str| t.get(k).and_then(|v| v.as_str()) == Some("true");
    Ok(Some(Transform {
        p0: p("p0"),
        p1: p("p1"),
        p2: p("p2"),
        out_lte_in: flag("out_lte_in"),
        out_gte_in: flag("out_gte_in"),
    }))
}

/// `transform` in `predict.c`, without knots.
fn transform(t: &Transform, y_in: f64) -> f64 {
    let mut y = if t.p0.is_some() || t.p1.is_some() || t.p2.is_some() {
        t.p0.unwrap_or(0.0) + t.p1.map_or(0.0, |p| p * y_in) + t.p2.map_or(0.0, |p| p * y_in * y_in)
    } else {
        y_in
    };
    if t.out_lte_in && y > y_in {
        y = y_in;
    }
    if t.out_gte_in && y < y_in {
        y = y_in;
    }
    y
}

type Svm = (f64, f64, Vec<f64>, Vec<Vec<f64>>);

/// The libsvm text model (`SVMModelParser` in `svm.cpp`): header lines up to `SV`, then one
/// line per support vector, `coef idx:value ...`.
fn parse_libsvm(text: &str, n_features: usize) -> Result<Svm, String> {
    let mut lines = text.lines();
    let (mut gamma, mut rho, mut total) = (None, None, None);
    for line in lines.by_ref() {
        let mut it = line.split_whitespace();
        let key = it.next().unwrap_or("");
        let val = it.next();
        let num = |v: Option<&str>| -> Result<f64, String> {
            v.and_then(|s| s.parse().ok())
                .ok_or_else(|| format!("bad {key} line"))
        };
        match key {
            "SV" => break,
            "svm_type" if val != Some("nu_svr") => return Err("svm_type must be nu_svr".into()),
            "kernel_type" if val != Some("rbf") => return Err("kernel_type must be rbf".into()),
            "nr_class" if val != Some("2") => return Err("nr_class must be 2".into()),
            "gamma" => gamma = Some(num(val)?),
            "rho" => rho = Some(num(val)?),
            "total_sv" => total = Some(num(val)? as usize),
            "svm_type" | "kernel_type" | "nr_class" | "label" | "nr_sv" | "probA" | "probB"
            | "" => {}
            other => return Err(format!("unknown libsvm key {other}")),
        }
    }
    let (gamma, rho, total) = (
        gamma.ok_or("no gamma")?,
        rho.ok_or("no rho")?,
        total.ok_or("no total_sv")?,
    );
    let mut coef = Vec::with_capacity(total);
    let mut sv = Vec::with_capacity(total);
    for line in lines.filter(|l| !l.trim().is_empty()) {
        let mut it = line.split_whitespace();
        let c: f64 = it
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or("bad SV coefficient")?;
        let mut v = vec![0.0; n_features];
        for node in it {
            let (i, x) = node.split_once(':').ok_or("bad SV node")?;
            let i: usize = i.parse().map_err(|_| "bad SV index")?;
            let x: f64 = x.parse().map_err(|_| "bad SV value")?;
            if i == 0 || i > n_features {
                return Err(format!("SV index {i} out of range"));
            }
            v[i - 1] = x;
        }
        coef.push(c);
        sv.push(v);
    }
    if sv.len() != total {
        return Err(format!("total_sv {total} but {} SV lines", sv.len()));
    }
    Ok((gamma, rho, coef, sv))
}
