//! The FP16 converter for HDR capture (stage 4, Task 23): an scRGB capture texture
//! (`R16G16B16A16_FLOAT`) drawn into the sink's pool texture, either 8-bit sRGB for an
//! SDR recording of an HDR display or P010 BT.2020 PQ for an HDR10 recording. The math
//! is the spike's (spike doc B4); the shader source is `shaders/convert.hlsl`, compiled
//! at run time once per process. No luminance statistics (D-B1 fallback).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use dejavu_core::log;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BUFFER_DESC, D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RTV_DIMENSION_TEXTURE2D,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Buffer, ID3D11Device,
    ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_P010, DXGI_FORMAT_R16_UNORM,
    DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::core::Interface;

use super::device::GpuDevice;

/// The converter's HLSL, compiled at run time (never a build step).
const SOURCE: &str = include_str!("../../shaders/convert.hlsl");

/// What the converter writes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConvertOut {
    /// sRGB B8G8R8A8 with SDR white (`sdr_white_nits`) at 1.0.
    Bgra8 { sdr_white_nits: f32 },
    /// P010, BT.2020 PQ, limited range. Absolute luminance: `sdr_white_nits` is kept for
    /// the log and a later SDR-content scale, the math does not use it.
    P010Pq { sdr_white_nits: f32 },
}

impl ConvertOut {
    /// The format the destination texture must have.
    pub fn format(&self) -> DXGI_FORMAT {
        match self {
            ConvertOut::Bgra8 { .. } => DXGI_FORMAT_B8G8R8A8_UNORM,
            ConvertOut::P010Pq { .. } => DXGI_FORMAT_P010,
        }
    }

    fn white(&self) -> f32 {
        let (ConvertOut::Bgra8 { sdr_white_nits } | ConvertOut::P010Pq { sdr_white_nits }) = *self;
        if sdr_white_nits.is_finite() && sdr_white_nits >= 1.0 {
            sdr_white_nits
        } else {
            80.0
        }
    }
}

/// Times a shader set was compiled in this process.
static COMPILES: AtomicU32 = AtomicU32::new(0);

/// How many times this process compiled the converter's shaders (at most once).
#[doc(hidden)]
pub fn shader_compiles() -> u32 {
    COMPILES.load(Ordering::SeqCst)
}

struct Blobs {
    vs: Vec<u8>,
    bgra: Vec<u8>,
    y: Vec<u8>,
    uv: Vec<u8>,
}

/// The compiled shader blobs, compiled once per process; a failure is cached too, so a
/// machine without a working compiler logs it once and every engine falls back to SDR.
fn blobs() -> &'static Result<Blobs, String> {
    static BLOBS: OnceLock<Result<Blobs, String>> = OnceLock::new();
    BLOBS.get_or_init(|| {
        COMPILES.fetch_add(1, Ordering::SeqCst);
        let c = |entry: &str, target: &str| crate::dll::d3d_compile(SOURCE, entry, target);
        let r = (|| {
            Ok(Blobs {
                vs: c("vs", "vs_5_0")?,
                bgra: c("ps_bgra", "ps_5_0")?,
                y: c("ps_y", "ps_5_0")?,
                uv: c("ps_uv", "ps_5_0")?,
            })
        })();
        if let Err(e) = &r {
            log::write(&format!("hdr: converter unavailable ({e})"));
        }
        r
    })
}

/// True when the converter's shaders compiled (compiling them on the first call).
pub(crate) fn available() -> Result<(), String> {
    blobs().as_ref().map(|_| ()).map_err(Clone::clone)
}

pub struct Converter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    // `Bgra8`: the only pass. `P010Pq`: the luma pass; `second` is chroma.
    first: ID3D11PixelShader,
    second: Option<ID3D11PixelShader>,
    cb: ID3D11Buffer,
    out: ConvertOut,
    width: u32,
    height: u32,
}

fn hr(e: windows::core::Error) -> String {
    crate::mf::hr_text(e)
}

impl Converter {
    /// The pipeline for `w` x `h` destinations on `gpu`'s device. `P010Pq` needs an even
    /// size (the chroma plane is half size).
    pub fn new(gpu: &GpuDevice, w: u32, h: u32, out: ConvertOut) -> Result<Converter, String> {
        if matches!(out, ConvertOut::P010Pq { .. })
            && (!w.is_multiple_of(2) || !h.is_multiple_of(2))
        {
            return Err(format!("P010 needs an even size, not {w}x{h}"));
        }
        let b = blobs().as_ref().map_err(Clone::clone)?;
        let d = &gpu.device;
        let ps = |code: &[u8]| -> Result<ID3D11PixelShader, String> {
            let mut s = None;
            unsafe { d.CreatePixelShader(code, None, Some(&mut s)) }.map_err(hr)?;
            s.ok_or_else(|| "no pixel shader".to_owned())
        };
        let mut vs = None;
        unsafe { d.CreateVertexShader(&b.vs, None, Some(&mut vs)) }.map_err(hr)?;
        let vs = vs.ok_or("no vertex shader")?;
        let (first, second) = match out {
            ConvertOut::Bgra8 { .. } => (ps(&b.bgra)?, None),
            ConvertOut::P010Pq { .. } => (ps(&b.y)?, Some(ps(&b.uv)?)),
        };
        let white = out.white();
        let data = [80.0 / white, white / 80.0, 0.0f32, 0.0];
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let init = windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA {
            pSysMem: data.as_ptr().cast(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut cb = None;
        unsafe { d.CreateBuffer(&desc, Some(&init), Some(&mut cb)) }.map_err(hr)?;
        Ok(Converter {
            device: gpu.device.clone(),
            context: gpu.context.clone(),
            vs,
            first,
            second,
            cb: cb.ok_or("no constant buffer")?,
            out,
            width: w,
            height: h,
        })
    }

    /// What this converter writes.
    pub fn out(&self) -> ConvertOut {
        self.out
    }

    /// Draws `src` (FP16, at least this converter's size) into `dst` (`out().format()`,
    /// render-target bindable, this converter's size). A texture of the wrong format is
    /// an error, never a silent no-op: a render target that does not match draws nothing
    /// and the clip would be black while looking healthy.
    pub fn run(&mut self, src: &ID3D11Texture2D, dst: &ID3D11Texture2D) -> Result<(), String> {
        let (s, t) = (desc(src), desc(dst));
        if s.Format != DXGI_FORMAT_R16G16B16A16_FLOAT {
            return Err(format!(
                "converter source is format {}, not FP16",
                s.Format.0
            ));
        }
        if t.Format != self.out.format() || t.BindFlags & D3D11_BIND_RENDER_TARGET.0 as u32 == 0 {
            return Err(format!(
                "converter target is format {} (bind 0x{:x}), not {} as a render target",
                t.Format.0,
                t.BindFlags,
                self.out.format().0
            ));
        }
        if (t.Width, t.Height) != (self.width, self.height)
            || s.Width < self.width
            || s.Height < self.height
        {
            return Err(format!(
                "converter sizes: source {}x{}, target {}x{}, converter {}x{}",
                s.Width, s.Height, t.Width, t.Height, self.width, self.height
            ));
        }
        let srv = {
            let mut v: Option<ID3D11ShaderResourceView> = None;
            unsafe {
                self.device
                    .CreateShaderResourceView(src, None, Some(&mut v))
            }
            .map_err(hr)?;
            v.ok_or("no source view")?
        };
        let rtv = |format: DXGI_FORMAT| -> Result<ID3D11RenderTargetView, String> {
            let d = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: format,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut v = None;
            unsafe {
                self.device
                    .CreateRenderTargetView(dst, Some(&d), Some(&mut v))
            }
            .map_err(hr)?;
            v.ok_or_else(|| "no target view".to_owned())
        };
        let passes: Vec<(ID3D11RenderTargetView, &ID3D11PixelShader, u32, u32)> = match &self.second
        {
            None => vec![(
                rtv(DXGI_FORMAT_B8G8R8A8_UNORM)?,
                &self.first,
                self.width,
                self.height,
            )],
            Some(uv) => vec![
                (
                    rtv(DXGI_FORMAT_R16_UNORM)?,
                    &self.first,
                    self.width,
                    self.height,
                ),
                (
                    rtv(DXGI_FORMAT_R16G16_UNORM)?,
                    uv,
                    self.width / 2,
                    self.height / 2,
                ),
            ],
        };
        // The immediate context is shared with the encoder's threads: the multithread
        // lock keeps this pipeline state and its draws one uninterrupted sequence.
        let mt: Option<ID3D10Multithread> = self.context.cast().ok();
        if let Some(mt) = &mt {
            unsafe { mt.Enter() };
        }
        let c = &self.context;
        unsafe {
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.IASetInputLayout(None);
            c.VSSetShader(&self.vs, None);
            c.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
            c.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            for (view, ps, w, h) in &passes {
                let vp = D3D11_VIEWPORT {
                    Width: *w as f32,
                    Height: *h as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                };
                c.OMSetRenderTargets(Some(&[Some(view.clone())]), None);
                c.RSSetViewports(Some(&[vp]));
                c.PSSetShader(*ps, None);
                c.Draw(3, 0);
            }
            c.PSSetShaderResources(0, Some(&[None]));
            c.OMSetRenderTargets(None, None);
        }
        if let Some(mt) = &mt {
            unsafe { mt.Leave() };
        }
        Ok(())
    }
}

fn desc(t: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut d = D3D11_TEXTURE2D_DESC::default();
    unsafe { t.GetDesc(&mut d) };
    d
}

/// An FP16 texture filled with one scRGB value (`value` on R, G and B; 1.0 = 80 nits),
/// for the self-test and the fixtures. Filled on the GPU (a clear), so a 4K one costs no
/// CPU upload.
pub(crate) fn solid_fp16(
    gpu: &GpuDevice,
    w: u32,
    h: u32,
    value: f32,
) -> Result<ID3D11Texture2D, String> {
    let d = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        ..Default::default()
    };
    let mut t = None;
    unsafe { gpu.device.CreateTexture2D(&d, None, Some(&mut t)) }.map_err(hr)?;
    let t = t.ok_or("no FP16 texture")?;
    let mut v = None;
    unsafe { gpu.device.CreateRenderTargetView(&t, None, Some(&mut v)) }.map_err(hr)?;
    let v: ID3D11RenderTargetView = v.ok_or("no FP16 view")?;
    unsafe {
        gpu.context
            .ClearRenderTargetView(&v, &[value, value, value, 1.0])
    };
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn white_falls_back_to_80() {
        assert_eq!(
            ConvertOut::Bgra8 {
                sdr_white_nits: 0.0
            }
            .white(),
            80.0
        );
        assert_eq!(
            ConvertOut::Bgra8 {
                sdr_white_nits: f32::NAN
            }
            .white(),
            80.0
        );
        assert_eq!(
            ConvertOut::P010Pq {
                sdr_white_nits: 200.0
            }
            .white(),
            200.0
        );
    }

    #[test]
    fn shader_source_has_every_entry() {
        for e in ["vs(", "ps_bgra(", "ps_y(", "ps_uv("] {
            assert!(SOURCE.contains(e), "{e}");
        }
    }
}
