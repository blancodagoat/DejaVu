//! tools/release/release.ps1 rehearsed offline with -DryRun -ReleasesJson (no network, no writes
//! to any remote), its real-run target checks against a stub on 127.0.0.1 (never a real server),
//! plus the Forgejo workflow file.
#![cfg(windows)]

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

fn repo_root() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .unwrap();
    // canonicalize returns a \?\ path on Windows, which PowerShell's Join-Path rejects.
    PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\"))
}

fn script() -> PathBuf {
    repo_root().join("tools/release/release.ps1")
}

fn final_cargo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/final-Cargo.toml")
}

struct Sandbox {
    root: PathBuf,
    out: PathBuf,
    notes: PathBuf,
    setup: PathBuf,
    notices: PathBuf,
    releases: PathBuf,
    cargo: PathBuf,
}

impl Sandbox {
    fn new() -> Sandbox {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "dejavu-relpipe-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        let s = Sandbox {
            out: root.join("out"),
            notes: root.join("notes"),
            setup: root.join("DejaVu-Setup-fake.exe"),
            notices: root.join("notices.txt"),
            releases: root.join("releases.json"),
            cargo: final_cargo(),
            root,
        };
        fs::create_dir_all(&s.out).unwrap();
        fs::create_dir_all(&s.notes).unwrap();
        fs::write(&s.setup, b"abc").unwrap();
        fs::write(&s.notices, "notices\n").unwrap();
        fs::write(&s.releases, "[]").unwrap();
        s
    }

    /// Replaces the Cargo.toml the script reads.
    fn cargo_text(&mut self, text: &str) {
        self.cargo = self.root.join("Cargo.toml");
        fs::write(&self.cargo, text).unwrap();
    }

    fn notes(&self, tag: &str, text: &str) {
        fs::write(self.notes.join(format!("{tag}.md")), text).unwrap();
    }

    fn releases(&self, list: &Value) {
        fs::write(&self.releases, serde_json::to_string(list).unwrap()).unwrap();
    }

    /// Every argument but -OutDir.
    fn base_command(&self, tag: &str) -> Command {
        let mut c = Command::new("powershell.exe");
        c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(script())
            .args(["-Tag", tag, "-Setup"])
            .arg(&self.setup)
            .arg("-NotesDir")
            .arg(&self.notes)
            .arg("-Notices")
            .arg(&self.notices)
            .arg("-CargoToml")
            .arg(&self.cargo)
            .arg("-ReleasesJson")
            .arg(&self.releases)
            .args([
                "-Target",
                "0123456789abcdef0123456789abcdef01234567",
                "-DryRun",
            ])
            // No token: a real write could never succeed.
            .env_remove("FORGEJO_TOKEN");
        c
    }

    fn command(&self, tag: &str) -> Command {
        let mut c = self.base_command(tag);
        c.arg("-OutDir").arg(&self.out);
        c
    }

    fn run(&self, tag: &str) -> Run {
        Run::of(self.command(tag))
    }

    fn out_names(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(&self.out)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Run {
    code: i32,
    text: String,
}

impl Run {
    fn of(mut c: Command) -> Run {
        let o = c.output().expect("powershell.exe runs");
        let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&o.stderr));
        Run {
            code: o.status.code().unwrap_or(-1),
            text,
        }
    }

    fn lines_with(&self, needle: &str) -> Vec<&str> {
        self.text.lines().filter(|l| l.contains(needle)).collect()
    }

    fn has_write_line(&self) -> bool {
        self.text.contains("DRYRUN: POST") || self.text.contains("DRYRUN: PATCH")
    }
}

fn release(tag: &str, draft: bool, prerelease: bool) -> Value {
    json!({
        "id": 7,
        "tag_name": tag,
        "name": tag,
        "draft": draft,
        "prerelease": prerelease,
        "html_url": format!("https://git.blancodagoat.dev/blancodagoat/DejaVu/releases/tag/{tag}"),
        "assets": []
    })
}

const NOTES: &str = "# DejaVu 2.0.0\n\nRelease notes.\n";

#[test]
fn final_with_notes() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 0, "{}", r.text);
    let post = r.lines_with("DRYRUN: POST /repos/blancodagoat/DejaVu/releases ");
    assert_eq!(post.len(), 1, "{}", r.text);
    assert!(post[0].contains("\"draft\":true"), "{}", post[0]);
    assert!(post[0].contains("\"prerelease\":false"), "{}", post[0]);
    for name in [
        "DejaVu-Setup-2.0.0.exe",
        "DejaVu-Setup-2.0.0.exe.sha256",
        "THIRD-PARTY-NOTICES.txt",
    ] {
        let hits = r.lines_with(&format!("assets?name={name} "));
        assert_eq!(hits.len(), 1, "{name}\n{}", r.text);
    }
    assert!(!r.text.contains("assets?name=DejaVu.exe"));
    let last_upload = r.text.rfind("assets?name=").unwrap();
    let patch = r.text.find("DRYRUN: PATCH").expect("a PATCH line");
    assert!(patch > last_upload, "{}", r.text);
    assert!(
        r.text[patch..]
            .lines()
            .next()
            .unwrap()
            .contains("\"draft\":false")
    );
    assert_eq!(
        s.out_names(),
        [
            "DejaVu-Setup-2.0.0.exe",
            "DejaVu-Setup-2.0.0.exe.sha256",
            "THIRD-PARTY-NOTICES.txt"
        ]
    );
    assert!(
        r.text
            .contains("DRYRUN: newest final after publish: v2.0.0"),
        "{}",
        r.text
    );
}

#[test]
fn final_without_notes_fails() {
    let s = Sandbox::new();
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 3, "{}", r.text);
    assert!(!r.has_write_line());
    assert!(s.out_names().is_empty());
}

#[test]
fn beta_is_a_prerelease() {
    let mut s = Sandbox::new();
    s.cargo_text(
        "[workspace.package]
version = \"2.0.0-beta.2\"
",
    );
    let r = s.run("v2.0.0-beta.2");
    assert_eq!(r.code, 0, "{}", r.text);
    let post = r.lines_with("DRYRUN: POST /repos/blancodagoat/DejaVu/releases ");
    assert!(post[0].contains("\"prerelease\":true"), "{}", post[0]);
    assert!(post[0].contains("\"draft\":true"), "{}", post[0]);
    assert!(
        r.text.contains("DejaVu-Setup-2.0.0-beta.2.exe"),
        "{}",
        r.text
    );
    // No notes file: the fixed beta body (cut to 80 characters in the preview, so check the script).
    let src = fs::read_to_string(script()).unwrap();
    assert!(src.contains("Prerelease $Tag. Betas never show up in the update check."));
}

#[test]
fn bad_tags() {
    for tag in ["latest", "v1.5.3", "v2", "v2.0", "v2.0.0;x", "v2.0.0 x"] {
        let s = Sandbox::new();
        s.notes("v2.0.0", NOTES);
        let r = s.run(tag);
        assert_eq!(r.code, 2, "{tag}\n{}", r.text);
        assert!(!r.has_write_line(), "{tag}");
        assert!(s.out_names().is_empty(), "{tag}");
    }
}

#[test]
fn later_prereleases_refused() {
    for tag in ["v2.0.1-beta.1", "v2.1.0-rc.1"] {
        let s = Sandbox::new();
        let r = s.run(tag);
        assert_eq!(r.code, 2, "{tag}\n{}", r.text);
        assert!(
            r.text.contains(&format!(
                "prerelease tags other than v2.0.0-* are not supported by the file-version mapping: {tag}"
            )),
            "{}",
            r.text
        );
    }
}

#[test]
fn tag_must_match_cargo_version() {
    let s = Sandbox::new();
    s.notes("v2.0.1", NOTES);
    let r = s.run("v2.0.1");
    assert_eq!(r.code, 5, "{}", r.text);
    assert!(!r.text.contains("DRYRUN: POST"), "{}", r.text);
    assert!(s.out_names().is_empty());
}

#[test]
fn cargo_scan_stops_at_the_next_header() {
    // final-Cargo.toml has version = "9.9.9" under [workspace.dependencies]; a package table
    // without a version must not pick it up.
    let mut s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    s.cargo_text(
        "[workspace.package]
edition = \"2024\"

[workspace.dependencies]
version = \"9.9.9\"
",
    );
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 5, "{}", r.text);
    // And the real fixture still yields 2.0.0, not 9.9.9.
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    assert_eq!(s.run("v2.0.0").code, 0);
}

#[test]
fn missing_setup() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    fs::remove_file(&s.setup).unwrap();
    assert_eq!(s.run("v2.0.0").code, 4);
    assert!(s.out_names().is_empty());
}

#[test]
fn missing_notices() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    fs::remove_file(&s.notices).unwrap();
    assert_eq!(s.run("v2.0.0").code, 6);
    assert!(s.out_names().is_empty());
}

#[test]
fn oversize_asset_refused() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let f = fs::OpenOptions::new().write(true).open(&s.setup).unwrap();
    f.set_len(101 * 1024 * 1024).unwrap(); // sparse enough: NTFS zero-fills lazily
    drop(f);
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 7, "{}", r.text);
    assert!(
        r.text
            .contains("asset over Cloudflare's 100 MB cap: DejaVu-Setup-2.0.0.exe"),
        "{}",
        r.text
    );
    assert!(r.text.contains("server-side"), "{}", r.text);
    assert!(s.out_names().is_empty());
}

#[test]
fn published_tag_refused() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    s.releases(&json!([release("v2.0.0", false, false)]));
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 8, "{}", r.text);
    assert!(!r.has_write_line());

    s.releases(&json!([release("v2.0.0", true, false)]));
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(r.text.contains("reuse draft"), "{}", r.text);
}

#[test]
fn checksum_line() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 0, "{}", r.text);
    let bytes = fs::read(s.out.join("DejaVu-Setup-2.0.0.exe.sha256")).unwrap();
    assert!(!bytes.starts_with(&[0xEF, 0xBB, 0xBF]), "BOM");
    let text = String::from_utf8(bytes).unwrap();
    // SHA-256 of "abc".
    assert_eq!(
        text,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  DejaVu-Setup-2.0.0.exe\n"
    );
    let ok = text.len() == 64 + 2 + "DejaVu-Setup-2.0.0.exe".len() + 1
        && text[..64]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && &text[64..66] == "  "
        && text.ends_with("DejaVu-Setup-2.0.0.exe\n");
    assert!(ok, "{text:?}");
    // Cross-check with the OS tool.
    let o = Command::new("certutil.exe")
        .args(["-hashfile"])
        .arg(s.out.join("DejaVu-Setup-2.0.0.exe"))
        .arg("SHA256")
        .output()
        .unwrap();
    let certutil = String::from_utf8_lossy(&o.stdout).to_lowercase();
    assert!(certutil.contains(&text[..64]), "{certutil}");
}

#[test]
fn dry_run_default_outdir_is_temp() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let c2 = s.base_command("v2.0.0");
    let r = Run::of(c2);
    assert_eq!(r.code, 0, "{}", r.text);
    let line = r.lines_with("DRYRUN: OutDir ")[0];
    let dir = PathBuf::from(line.trim_start_matches("DRYRUN: OutDir ").trim());
    let temp = std::env::temp_dir().to_string_lossy().to_lowercase();
    let temp = temp.trim_end_matches('\\');
    assert!(
        dir.to_string_lossy().to_lowercase().starts_with(temp),
        "{dir:?} not under {temp}"
    );
    assert!(dir.join("DejaVu-Setup-2.0.0.exe.sha256").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dry_run_never_writes() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let sys = std::env::var("SystemRoot").unwrap();
    let path = format!("{sys}\\System32;{sys}\\System32\\WindowsPowerShell\\v1.0");
    let mut c = s.command("v2.0.0");
    c.env("PATH", path)
        .env_remove("FORGEJO_TOKEN")
        .args(["-Api", "http://127.0.0.1:9"]);
    let r = Run::of(c);
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(r.text.contains("no network"), "{}", r.text);
}

#[test]
fn window_warning() {
    let mut s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let mut list: Vec<Value> = (0..10)
        .map(|n| release(&format!("v2.0.0-rc.{n}"), n % 2 == 1, n % 2 == 0))
        .collect();
    list.push(release("v1.5.2", false, false));
    s.releases(&json!(list));
    // A new beta lands on top of ten older prereleases: no final left in the window.
    s.cargo_text(
        "[workspace.package]
version = \"2.0.0-beta.9\"
",
    );
    let r = s.run("v2.0.0-beta.9");
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(r.text.contains("DRYRUN: WARNING"), "{}", r.text);

    // A final on top has nothing newer than itself: no warning.
    s.cargo_text(
        "[workspace.package]
version = \"2.0.0\"
",
    );
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(!r.text.contains("DRYRUN: WARNING"), "{}", r.text);
    assert!(
        r.text.contains("newest final after publish: v2.0.0"),
        "{}",
        r.text
    );

    // Nine prereleases plus the new one are ten releases newer than v1.5.2: warn.
    let mut list: Vec<Value> = (0..9)
        .map(|n| release(&format!("v2.0.0-rc.{n}"), false, true))
        .collect();
    list.push(release("v1.5.2", false, false));
    s.releases(&json!(list));
    s.cargo_text(
        "[workspace.package]
version = \"2.0.0-beta.9\"
",
    );
    let r = s.run("v2.0.0-beta.9");
    assert!(
        r.text.contains("newest final after publish: v1.5.2"),
        "{}",
        r.text
    );
    assert!(r.text.contains("DRYRUN: WARNING"), "10 newer: {}", r.text);
}

/// One `- name:` step of a workflow job: its whole text and the text of its `run:` script.
struct Step {
    text: String,
    run: String,
}

/// Splits the steps of a workflow file by their `      - ` lines (six spaces, the job's
/// `steps:` indent) and collects each step's `run:` text, block or single line.
fn steps(y: &str) -> Vec<Step> {
    let mut out: Vec<Step> = Vec::new();
    let mut in_steps = false;
    for line in y.lines() {
        if line.trim_end() == "    steps:" {
            in_steps = true;
            continue;
        }
        if !in_steps {
            continue;
        }
        if line.starts_with("      - ") {
            out.push(Step {
                text: String::new(),
                run: String::new(),
            });
        }
        if let Some(s) = out.last_mut() {
            s.text.push_str(line);
            s.text.push('\n');
        }
    }
    for s in &mut out {
        let mut run_indent: Option<usize> = None;
        for line in s.text.lines() {
            let indent = line.len() - line.trim_start().len();
            let body = line.trim_start().trim_start_matches("- ");
            if let Some(ri) = run_indent {
                if line.trim().is_empty() || indent > ri {
                    s.run.push_str(line);
                    s.run.push('\n');
                    continue;
                }
                run_indent = None;
            }
            if let Some(rest) = body.strip_prefix("run:") {
                let rest = rest.trim();
                if rest == "|" || rest == ">" {
                    run_indent = Some(indent);
                } else {
                    s.run.push_str(rest);
                    s.run.push('\n');
                }
            }
        }
    }
    out
}

fn check_binary(file: &Path) -> Run {
    let mut c = Command::new("powershell.exe");
    c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(repo_root().join("tools/release/check-binary.ps1"))
        .arg("-Path")
        .arg(file);
    Run::of(c)
}

#[test]
fn check_binary_catches_paths() {
    let dir = std::env::temp_dir().join(format!("dejavu-chkbin-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let clean = dir.join("clean.bin");
    fs::write(
        &clean,
        b"MZ\0\0 /dejavu/crates/dejavu/src/main.rs /cargo/registry/src/x \0\0",
    )
    .unwrap();
    let r = check_binary(&clean);
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(r.text.contains("clean:"), "{}", r.text);

    let wide: Vec<u8> = r"Users\x"
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    for (name, bytes) in [
        ("users", b"..\0C:\\Users\\someone\\x.rs\0".to_vec()),
        ("dev", b"..\0src/dejavu-dev/x\0".to_vec()),
        (
            "registry",
            b"..\0C:\\home\\.cargo\\registry\\src\\a.rs\0".to_vec(),
        ),
        ("pdb", b"..\0D:\\build\\out\\DejaVu.pdb\0".to_vec()),
        ("wide", wide),
    ] {
        let f = dir.join(format!("{name}.bin"));
        fs::write(&f, bytes).unwrap();
        let r = check_binary(&f);
        assert_eq!(r.code, 1, "{name}: {}", r.text);
        assert!(r.text.contains("offset"), "{name}: {}", r.text);
    }

    let both = dir.join("both.bin");
    fs::write(&both, b"C:\\Users\\someone\\x.rs dejavu-dev").unwrap();
    let r = check_binary(&both);
    assert_eq!(r.code, 1, "{}", r.text);
    assert!(
        r.text.contains(r"Users\") && r.text.contains("dejavu-dev"),
        "{}",
        r.text
    );
    let _ = fs::remove_dir_all(&dir);
}

fn check_binary_as(file: &Path, user: &str) -> Run {
    let mut c = Command::new("powershell.exe");
    c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(repo_root().join("tools/release/check-binary.ps1"))
        .arg("-Path")
        .arg(file)
        .env("USERNAME", user);
    Run::of(c)
}

#[test]
fn check_binary_user_name_needs_a_whole_word() {
    let dir = std::env::temp_dir().join(format!("dejavu-chkuser-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let f = dir.join("a.bin");
    fs::write(&f, b"..\0 usermanager administrator zork1234x \0").unwrap();
    // Short and generic names never flag; a longer name inside a word does not either.
    for user in ["us", "user", "admin", "zork1234"] {
        let r = check_binary_as(&f, user);
        assert_eq!(r.code, 0, "{user}: {}", r.text);
    }
    fs::write(&f, b"..\0 D:\\zork1234\\x.rs \0").unwrap();
    let r = check_binary_as(&f, "zork1234");
    assert_eq!(r.code, 1, "{}", r.text);
    assert!(r.text.contains("user name"), "{}", r.text);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn release_flags_content() {
    let dir = std::env::temp_dir().join(format!("dejavu-flags-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let env_file = dir.join("github_env.txt");
    fs::write(&env_file, "").unwrap();
    let run = |envs: &[(&str, &str)]| {
        let mut c = Command::new("pwsh.exe");
        c.args(["-NoProfile", "-Command"])
            .arg(format!(
                ". '{}'",
                repo_root()
                    .join("tools/release/release-flags.ps1")
                    .display()
            ))
            .env("GITHUB_ENV", &env_file)
            .env_remove("RUSTFLAGS")
            .env_remove("CFLAGS");
        for (k, v) in envs {
            c.env(k, v);
        }
        Run::of(c)
    };
    let r = run(&[]);
    assert_eq!(r.code, 0, "{}", r.text);
    let text = fs::read_to_string(&env_file).unwrap();
    let line = |key: &str| {
        text.lines()
            .find(|l| l.starts_with(key))
            .unwrap_or_else(|| panic!("no {key} line in {text}"))
            .to_string()
    };
    let rf = line("RUSTFLAGS=");
    assert!(rf.contains("--remap-path-prefix="), "{rf}");
    assert!(rf.contains("=/dejavu"), "{rf}");
    assert!(rf.contains("=/cargo"), "{rf}");
    assert!(rf.contains("=/rustc"), "{rf}");
    assert!(rf.contains("/PDBALTPATH:%_PDB%"), "{rf}");
    assert!(rf.contains("crt-static"), "{rf}");
    assert!(line("CFLAGS=").contains("/d1trimfile:"), "{text}");

    // A CARGO_HOME with a space would split the flags: the script stops instead.
    let r = run(&[("CARGO_HOME", r"C:\Program Files\cargo home")]);
    assert_ne!(r.code, 0, "{}", r.text);
    assert!(r.text.contains("whitespace"), "{}", r.text);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn workflow_file() {
    let path = repo_root().join(".forgejo/workflows/release.yml");
    let y = fs::read_to_string(&path).unwrap();
    assert!(y.contains("tags: ['v2*']"), "{y}");
    assert!(!y.contains("branches"), "triggers on tags only");
    // The runner label build.yml uses; plain git, no Node-based checkout action.
    let has_line = |want: &str| y.lines().any(|l| l.trim_end() == want);
    assert!(has_line("    runs-on: windows"), "{y}");
    assert!(!y.contains("actions/checkout"), "{y}");
    assert!(!y.contains("dejavu-win-host"), "{y}");
    assert!(
        y.contains(r"VCVARS: C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"),
        "{y}"
    );
    assert!(
        y.contains("git submodule update --init --depth 1 third_party/SVT-AV1"),
        "{y}"
    );
    assert!(y.contains("tools/installer/build.ps1"));
    assert!(y.contains("tools/release/release.ps1"));
    assert!(y.contains("tools/release/release-flags.ps1"));
    assert!(y.contains("tools/release/check-binary.ps1"));
    assert!(y.contains("FORGEJO_TOKEN: ${{ secrets.RELEASE_TOKEN }}"));

    // Repository guard: a job-level if, and a first step that stops on its own too.
    assert!(
        has_line("    if: github.repository == 'blancodagoat/DejaVu'"),
        "{y}"
    );
    let st = steps(&y);
    assert!(st.len() >= 5, "{y}");
    assert!(
        st[0]
            .run
            .contains("$env:GITHUB_REPOSITORY -ne 'blancodagoat/DejaVu'"),
        "the guard is the first step: {}",
        st[0].text
    );
    assert!(st[0].run.contains("exit 1"), "{}", st[0].text);
    assert!(st[0].text.contains("shell: pwsh"), "{}", st[0].text);

    // Inputs reach scripts only through env, never pasted into run text.
    assert!(y.contains("TAG: ${{ github.ref_name }}"), "{y}");
    assert!(y.contains("TARGET: ${{ github.sha }}"), "{y}");
    for s in &st {
        assert!(
            !s.run.contains("${{"),
            "an expression inside run text: {}",
            s.text
        );
        if s.run.contains("cargo ") {
            assert!(s.text.contains("shell: cmd"), "{}", s.text);
            let call = s.run.find("call \"%VCVARS%\"").expect("vcvars first");
            assert!(call < s.run.find("cargo ").unwrap(), "{}", s.text);
        }
    }
    // The shipped exe is built with the path-remap flags, then scanned before packaging.
    let build = st
        .iter()
        .position(|s| s.run.contains("cargo build --release"))
        .expect("a build step");
    let flags = st
        .iter()
        .position(|s| s.run.contains("release-flags.ps1"))
        .expect("a flags step");
    assert!(flags < build, "{y}");
    let scan = st
        .iter()
        .position(|s| s.run.contains("check-binary.ps1"))
        .expect("a scan step");
    let pack = st
        .iter()
        .position(|s| s.run.contains("tools/installer/build.ps1"))
        .expect("an installer step");
    assert!(build < scan && scan < pack, "{y}");
    assert!(
        st[scan].run.contains("target/release/DejaVu.exe"),
        "{}",
        st[scan].text
    );
    assert!(
        st[scan].run.contains("exit $LASTEXITCODE"),
        "{}",
        st[scan].text
    );
    let publish = st
        .iter()
        .find(|s| s.run.contains("tools/release/release.ps1"))
        .expect("a publish step");
    assert!(publish.text.contains("shell: pwsh"), "{}", publish.text);
    assert!(publish.text.contains("TAG: ${{ github.ref_name }}"));
    assert!(
        publish
            .run
            .contains(r"$env:TAG -cnotmatch '^v2\.[0-9]+\.[0-9]+(-beta\.[0-9]+)?\z'"),
        "{}",
        publish.text
    );
    assert!(
        publish
            .run
            .contains("tools/release/release.ps1 -Tag $env:TAG -Target $env:TARGET"),
        "{}",
        publish.text
    );
    let check = publish.run.find("-cnotmatch").unwrap();
    assert!(
        check < publish.run.find("release.ps1").unwrap(),
        "{}",
        publish.text
    );
    // The guard comes before the checkout, so nothing is fetched outside the public repo.
    let checkout = st
        .iter()
        .position(|s| s.run.contains("git init"))
        .expect("a checkout step");
    assert!(checkout > 0);
    // cmd echoes each command it runs; the token line must never be printed, masked or not.
    assert!(
        st[checkout].run.trim_start().starts_with("@echo off\n"),
        "{}",
        st[checkout].text
    );
    assert!(
        st[checkout].text.contains("shell: cmd"),
        "{}",
        st[checkout].text
    );

    let last = y.lines().rev().find(|l| !l.trim().is_empty()).unwrap();
    assert_eq!(last.trim(), "exit $LASTEXITCODE", "{y}");
    assert!(!y.to_lowercase().contains("github.com"));
}

#[test]
fn steps_parser_sees_run_blocks() {
    // Proves the parser on a known input, so the workflow_file checks are not vacuous.
    let y = "jobs:\n  a:\n    steps:\n      - name: one\n        shell: cmd\n        run: |\n          call \"%VCVARS%\"\n          cargo x ${{ bad }}\n        env:\n          K: ${{ ok }}\n      - run: echo hi\n";
    let st = steps(y);
    assert_eq!(st.len(), 2);
    assert!(st[0].run.contains("${{ bad }}"));
    assert!(!st[0].run.contains("${{ ok }}"));
    assert_eq!(st[1].run, "echo hi\n");
}

// ---------------------------------------------------------------- real runs against a local stub

/// A tiny HTTP server on 127.0.0.1 that answers the Forgejo calls the script makes and logs
/// each request as "METHOD path auth=<bool>". Nothing it answers can reach a real server.
struct Stub {
    api: String,
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    port: u16,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Stub {
    fn new(commit_status: u16) -> Stub {
        Stub::with_branch(commit_status, None)
    }

    /// `branch_tip`: the commit id the branches API reports, or None for a 404.
    fn with_branch(commit_status: u16, branch_tip: Option<&str>) -> Stub {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (log2, stop2) = (log.clone(), stop.clone());
        let branch_tip = branch_tip.map(str::to_string);
        let thread = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut conn) = conn else { continue };
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    continue;
                }
                let mut auth = false;
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if lower.starts_with("authorization:") {
                        auth = true;
                    }
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                log2.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(format!("{method} {path} auth={auth}"));
                let (status, text) = if method == "GET" && path.contains("/git/commits/") {
                    (commit_status, "{\"sha\":\"x\"}".to_string())
                } else if method == "GET" && path.contains("/branches/") {
                    match &branch_tip {
                        Some(id) => (
                            200,
                            format!("{{\"name\":\"b\",\"commit\":{{\"id\":\"{id}\"}}}}"),
                        ),
                        None => (404, "{}".to_string()),
                    }
                } else if method == "GET" && path.contains("/releases/tags/") {
                    (404, "{}".to_string())
                } else if method == "GET" {
                    (200, "[]".to_string())
                } else {
                    (201, "{\"id\":1}".to_string())
                };
                let _ = write!(
                    conn,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
            }
        });
        Stub {
            api: format!("http://127.0.0.1:{port}/api/v1"),
            log,
            stop,
            port,
            thread: Some(thread),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.log.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

const FAKE_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn head_sha() -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(repo_root())
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
    assert_eq!(s.len(), 40, "{s}");
    s
}

impl Sandbox {
    /// A real run (no -DryRun, no -ReleasesJson) from inside the repo, with a dummy token and
    /// GITHUB_SHA unset, against `api`.
    fn real_command(&self, api: &str) -> Command {
        let mut c = Command::new("powershell.exe");
        c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(script())
            .args(["-Tag", "v2.0.0", "-Setup"])
            .arg(&self.setup)
            .arg("-NotesDir")
            .arg(&self.notes)
            .arg("-Notices")
            .arg(&self.notices)
            .arg("-CargoToml")
            .arg(&self.cargo)
            .arg("-OutDir")
            .arg(&self.out)
            .args(["-Api", api])
            .current_dir(repo_root())
            .env("FORGEJO_TOKEN", "dummy-not-a-token")
            .env_remove("GITHUB_SHA");
        c
    }
}

#[test]
fn real_run_needs_target() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    // Inside the repo the old HEAD fallback would have resolved; port 9 refuses any call.
    let r = Run::of(s.real_command("http://127.0.0.1:9"));
    assert_eq!(r.code, 10, "{}", r.text);
    assert!(
        r.text
            .contains("pass -Target <sha of the e1-public commit>"),
        "{}",
        r.text
    );
    assert!(s.out_names().is_empty());
}

#[test]
fn dry_run_still_resolves_head() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let mut c = Command::new("powershell.exe");
    c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(script())
        .args(["-Tag", "v2.0.0", "-Setup"])
        .arg(&s.setup)
        .arg("-NotesDir")
        .arg(&s.notes)
        .arg("-Notices")
        .arg(&s.notices)
        .arg("-CargoToml")
        .arg(&s.cargo)
        .arg("-ReleasesJson")
        .arg(&s.releases)
        .arg("-OutDir")
        .arg(&s.out)
        .arg("-DryRun")
        .current_dir(repo_root())
        .env_remove("FORGEJO_TOKEN")
        .env_remove("GITHUB_SHA");
    let r = Run::of(c);
    assert_eq!(r.code, 0, "{}", r.text);
    let head = head_sha();
    assert!(
        r.text.contains(&format!("DRYRUN: target {head}")),
        "{head}\n{}",
        r.text
    );
}

#[test]
fn real_run_refuses_unknown_target() {
    let stub = Stub::new(404);
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let mut c = s.real_command(&stub.api);
    c.args(["-Target", FAKE_SHA]);
    let r = Run::of(c);
    assert_eq!(r.code, 11, "{}", r.text);
    assert!(
        r.text.contains(&format!(
            "target {FAKE_SHA} is not on blancodagoat/DejaVu; push e1-public first"
        )),
        "{}",
        r.text
    );
    let reqs = stub.requests();
    assert_eq!(
        reqs,
        [format!(
            "GET /api/v1/repos/blancodagoat/DejaVu/git/commits/{FAKE_SHA} auth=false"
        )],
        "{}",
        r.text
    );
    assert!(s.out_names().is_empty());
}

#[test]
fn real_run_refuses_non_public_branch_target() {
    // -PublicBranch HEAD: a ref that always exists here and is not FAKE_SHA. No ref is made.
    let stub = Stub::new(200);
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let mut c = s.real_command(&stub.api);
    c.args(["-Target", FAKE_SHA, "-PublicBranch", "HEAD"]);
    let r = Run::of(c);
    assert_eq!(r.code, 12, "{}", r.text);
    let head = head_sha();
    assert!(
        r.text.contains(&format!(
            "target {FAKE_SHA} is not the tip of HEAD ({head})"
        )),
        "{}",
        r.text
    );
    let reqs = stub.requests();
    assert!(
        reqs.iter()
            .all(|q| !q.starts_with("POST") && !q.starts_with("PATCH")),
        "{reqs:?}"
    );
    assert_eq!(reqs.len(), 1, "{reqs:?}");
}

#[test]
fn real_run_accepts_public_branch_tip() {
    // The target check passes; the next check (a setup with no version resource) stops it,
    // still before any write.
    let stub = Stub::new(200);
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let head = head_sha();
    let mut c = s.real_command(&stub.api);
    c.args(["-Target", &head, "-PublicBranch", "HEAD"]);
    let r = Run::of(c);
    assert_eq!(r.code, 5, "{}", r.text);
    assert!(
        r.text.contains("setup has no version resource"),
        "{}",
        r.text
    );
    assert!(
        r.text
            .contains(&format!("target {head} is on blancodagoat/DejaVu")),
        "{}",
        r.text
    );
    let reqs = stub.requests();
    assert!(
        reqs.iter()
            .all(|q| !q.starts_with("POST") && !q.starts_with("PATCH")),
        "{reqs:?}"
    );
}

const NO_REF: &str = "s5r-no-such-branch-anywhere";

/// A real run with -Target FAKE_SHA and a -PublicBranch that has no local ref, as on the
/// runner, whose checkout fetches only the tagged commit.
fn run_without_the_ref(stub: &Stub) -> (Run, Vec<String>) {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let mut c = s.real_command(&stub.api);
    c.args(["-Target", FAKE_SHA, "-PublicBranch", NO_REF]);
    let r = Run::of(c);
    assert!(s.out_names().is_empty(), "{}", r.text);
    let reqs = stub.requests();
    assert!(
        reqs.iter()
            .all(|q| !q.starts_with("POST") && !q.starts_with("PATCH")),
        "{reqs:?}"
    );
    (r, reqs)
}

#[test]
fn real_run_checks_the_remote_branch_without_the_ref() {
    // The target check passes against the public repo's branch; the setup check stops it.
    let stub = Stub::with_branch(200, Some(FAKE_SHA));
    let (r, reqs) = run_without_the_ref(&stub);
    assert_eq!(r.code, 5, "{}", r.text);
    assert!(!r.text.contains("skipped"), "{}", r.text);
    assert!(
        r.text.contains(&format!(
            "target {FAKE_SHA} is on blancodagoat/DejaVu and is the tip of {NO_REF} there"
        )),
        "{}",
        r.text
    );
    assert_eq!(
        reqs[..2],
        [
            format!("GET /api/v1/repos/blancodagoat/DejaVu/git/commits/{FAKE_SHA} auth=false"),
            format!("GET /api/v1/repos/blancodagoat/DejaVu/branches/{NO_REF} auth=false"),
        ],
        "{}",
        r.text
    );
}

#[test]
fn real_run_refuses_a_target_that_is_not_the_remote_tip() {
    // A commit that is on the public repo but is not its branch tip: an older or side commit.
    let other = "fedcba9876543210fedcba9876543210fedcba98";
    let stub = Stub::with_branch(200, Some(other));
    let (r, reqs) = run_without_the_ref(&stub);
    assert_eq!(r.code, 12, "{}", r.text);
    assert!(
        r.text.contains(&format!(
            "target {FAKE_SHA} is not the tip of {NO_REF} on blancodagoat/DejaVu ({other})"
        )),
        "{}",
        r.text
    );
    assert_eq!(reqs.len(), 2, "{reqs:?}");
}

#[test]
fn real_run_refuses_when_the_remote_branch_is_unknown() {
    // No local ref and no such branch on the public repo: refuse, never skip.
    let stub = Stub::with_branch(200, None);
    let (r, reqs) = run_without_the_ref(&stub);
    assert_eq!(r.code, 12, "{}", r.text);
    assert!(
        r.text.contains(&format!(
            "cannot read the tip of {NO_REF} on blancodagoat/DejaVu"
        )),
        "{}",
        r.text
    );
    assert_eq!(reqs.len(), 2, "{reqs:?}");
}

#[test]
fn real_run_refuses_a_target_that_is_not_a_sha() {
    for t in [
        "HEAD",
        "e1-public",
        "abc",
        "0123456789ABCDEF0123456789ABCDEF01234567",
    ] {
        let s = Sandbox::new();
        s.notes("v2.0.0", NOTES);
        let mut c = s.real_command("http://127.0.0.1:9");
        c.args(["-Target", t]);
        let r = Run::of(c);
        assert_eq!(r.code, 11, "{t}\n{}", r.text);
        assert!(
            r.text.contains("is not a full commit sha"),
            "{t}\n{}",
            r.text
        );
    }
}

#[test]
#[ignore = "network"]
fn live_dry_run() {
    // The same dry run against the real API: anonymous GETs only.
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let mut c = Command::new("powershell.exe");
    c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(script())
        .args(["-Tag", "v2.0.0", "-Setup"])
        .arg(&s.setup)
        .arg("-NotesDir")
        .arg(&s.notes)
        .arg("-Notices")
        .arg(&s.notices)
        .arg("-CargoToml")
        .arg(final_cargo())
        .arg("-OutDir")
        .arg(&s.out)
        .args(["-Target", "abc", "-DryRun"])
        .env_remove("FORGEJO_TOKEN");
    let r = Run::of(c);
    println!("{}", r.text);
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(r.text.contains("DRYRUN: GET https://git.blancodagoat.dev/api/v1/repos/blancodagoat/DejaVu/releases?limit=10"));
    assert!(r.text.contains("newest final after publish: v2.0.0"));
}
