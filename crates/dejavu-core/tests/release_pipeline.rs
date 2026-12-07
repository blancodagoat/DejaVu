//! tools/release/release.ps1 rehearsed offline with -DryRun -ReleasesJson (no network, no writes
//! to any remote), its real runs against a stub on 127.0.0.1 (never a real server), on both
//! forges: GitHub (the default, the public home) and Forgejo (what shipped 1.5.x reads), plus
//! the Forgejo workflow file.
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
            .env_remove("FORGEJO_TOKEN")
            .env_remove("GITHUB_TOKEN");
        c
    }

    fn command(&self, tag: &str) -> Command {
        let mut c = self.base_command(tag);
        c.arg("-OutDir").arg(&self.out);
        c
    }

    /// A dry run on the default forge (GitHub).
    fn run(&self, tag: &str) -> Run {
        Run::of(self.command(tag))
    }

    /// A dry run with `-Forge forge`.
    fn run_on(&self, forge: &str, tag: &str) -> Run {
        let mut c = self.command(tag);
        c.args(["-Forge", forge]);
        Run::of(c)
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
        [
            "DRYRUN: POST",
            "DRYRUN: PATCH",
            "DRYRUN: PUT",
            "DRYRUN: DELETE",
        ]
        .iter()
        .any(|w| self.text.contains(w))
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
    let r = s.run_on("forgejo", "v2.0.0");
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
    let r = s.run_on("forgejo", "v2.0.0-beta.2");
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
    let r = s.run_on("forgejo", "v2.0.0");
    assert_eq!(r.code, 7, "{}", r.text);
    assert!(
        r.text
            .contains("asset over Cloudflare's 100 MB cap: DejaVu-Setup-2.0.0.exe"),
        "{}",
        r.text
    );
    assert!(r.text.contains("server-side"), "{}", r.text);
    assert!(s.out_names().is_empty());
    // GitHub keeps the same cap: a setup that large means the build went wrong.
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 7, "{}", r.text);
    assert!(
        r.text.contains(
            "asset over the 100 MB cap: DejaVu-Setup-2.0.0.exe; a 2.0 setup is about 41 MB"
        ),
        "{}",
        r.text
    );
    assert!(!r.has_write_line());
    assert!(s.out_names().is_empty());
}

#[test]
fn published_tag_refused() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    s.releases(&json!([release("v2.0.0", false, false)]));
    let r = s.run_on("forgejo", "v2.0.0");
    assert_eq!(r.code, 8, "{}", r.text);
    assert!(!r.has_write_line());

    s.releases(&json!([release("v2.0.0", true, false)]));
    let r = s.run_on("forgejo", "v2.0.0");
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
    // Canonical on both sides: a runner's TEMP can be an 8.3 short path (RUNNER~1) while
    // the script reports the long one.
    let temp = std::fs::canonicalize(std::env::temp_dir()).unwrap();
    let canon = std::fs::canonicalize(&dir).unwrap();
    assert!(canon.starts_with(&temp), "{dir:?} not under {temp:?}");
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
        .env_remove("GITHUB_TOKEN")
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
    let r = s.run_on("forgejo", "v2.0.0-beta.9");
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(r.text.contains("DRYRUN: WARNING"), "{}", r.text);

    // A final on top has nothing newer than itself: no warning.
    s.cargo_text(
        "[workspace.package]
version = \"2.0.0\"
",
    );
    let r = s.run_on("forgejo", "v2.0.0");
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
    let r = s.run_on("forgejo", "v2.0.0-beta.9");
    assert!(
        r.text.contains("newest final after publish: v1.5.2"),
        "{}",
        r.text
    );
    assert!(r.text.contains("DRYRUN: WARNING"), "10 newer: {}", r.text);
    assert!(
        r.text.contains("update checks read ?limit=10"),
        "{}",
        r.text
    );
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
            .contains("tools/release/release.ps1 -Tag $env:TAG -Target $env:TARGET -Forge forgejo"),
        "{}",
        publish.text
    );
    // GitHub is release.ps1's default; this workflow only ever publishes the Forgejo copy, and
    // says the documented path is the by-hand GitHub run.
    assert!(y.contains("Not the documented release path."), "{y}");
    assert!(
        y.contains("releases are made by hand, on the owner's go"),
        "{y}"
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
    // github.com appears only in comments, naming the public home; nothing runs against it.
    assert!(y.contains("github.com/blancodagoat/DejaVu"), "{y}");
    for l in y
        .lines()
        .filter(|l| l.to_lowercase().contains("github.com"))
    {
        assert!(
            l.trim_start().starts_with('#'),
            "github.com outside a comment: {l}"
        );
    }
    assert!(!y.to_lowercase().contains("gitlab"), "{y}");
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
    /// A real run (no -DryRun, no -ReleasesJson) on Forgejo from inside the repo, with a dummy
    /// token and GITHUB_SHA unset, against `api`.
    fn real_command(&self, api: &str) -> Command {
        self.real_command_on("forgejo", api)
    }

    /// The same real run with `-Forge forge` and that forge's token variable set to a dummy.
    fn real_command_on(&self, forge: &str, api: &str) -> Command {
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
            .args(["-Api", api, "-Forge", forge])
            .current_dir(repo_root())
            .env_remove("FORGEJO_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env(token_var(forge), "dummy-not-a-token")
            .env_remove("GITHUB_SHA");
        c
    }
}

fn token_var(forge: &str) -> &'static str {
    match forge {
        "github" => "GITHUB_TOKEN",
        "forgejo" => "FORGEJO_TOKEN",
        other => panic!("no forge {other}"),
    }
}

#[test]
fn real_run_needs_target() {
    for forge in ["github", "forgejo"] {
        let s = Sandbox::new();
        s.notes("v2.0.0", NOTES);
        // Inside the repo the old HEAD fallback would have resolved; port 9 refuses any call.
        let r = Run::of(s.real_command_on(forge, "http://127.0.0.1:9"));
        assert_eq!(r.code, 10, "{forge}\n{}", r.text);
        assert!(
            r.text
                .contains("pass -Target <sha of the e1-public commit>"),
            "{forge}\n{}",
            r.text
        );
        assert!(s.out_names().is_empty());
    }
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
        .env_remove("GITHUB_TOKEN")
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
    for forge in ["github", "forgejo"] {
        for t in [
            "HEAD",
            "e1-public",
            "abc",
            "0123456789ABCDEF0123456789ABCDEF01234567",
        ] {
            let s = Sandbox::new();
            s.notes("v2.0.0", NOTES);
            let mut c = s.real_command_on(forge, "http://127.0.0.1:9");
            c.args(["-Target", t]);
            let r = Run::of(c);
            assert_eq!(r.code, 11, "{forge} {t}\n{}", r.text);
            assert!(
                r.text.contains("is not a full commit sha"),
                "{forge} {t}\n{}",
                r.text
            );
        }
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
        .args(["-Target", "abc", "-DryRun", "-Forge", "forgejo"])
        .env_remove("FORGEJO_TOKEN")
        .env_remove("GITHUB_TOKEN");
    let r = Run::of(c);
    println!("{}", r.text);
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(r.text.contains("DRYRUN: GET https://git.blancodagoat.dev/api/v1/repos/blancodagoat/DejaVu/releases?limit=10"));
    assert!(r.text.contains("newest final after publish: v2.0.0"));
}

// ---------------------------------------------------------------- GitHub, the public home

const GH_REPO: &str = "/repos/blancodagoat/DejaVu";
const GH_UPLOADS: &str = "https://uploads.github.com/repos/blancodagoat/DejaVu/releases";

/// A GitHub release as the releases API returns it.
fn github_release(id: u64, tag: &str, draft: bool, prerelease: bool) -> Value {
    json!({
        "id": id,
        "tag_name": tag,
        "name": tag,
        "draft": draft,
        "prerelease": prerelease,
        "html_url": format!("https://github.com/blancodagoat/DejaVu/releases/tag/{tag}"),
        "assets": []
    })
}

const GITHUB_FIXTURE: &str = include_str!("fixtures/github-releases-2.0.0.json");

#[test]
fn github_is_the_default_forge() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(
        r.text
            .contains("DRYRUN: forge github, https://api.github.com, blancodagoat/DejaVu"),
        "{}",
        r.text
    );
    let src = fs::read_to_string(script()).unwrap();
    assert!(src.contains("[string]$Forge = 'github'"), "the default");
    // The GitLab path is gone for good.
    assert!(
        !src.to_lowercase().contains("gitlab"),
        "a GitLab path is left"
    );
    // GitHub's API headers.
    for h in [
        "Accept: application/vnd.github+json",
        "X-GitHub-Api-Version: 2022-11-28",
        "User-Agent: DejaVu-release",
        "Authorization: Bearer $Token",
    ] {
        assert!(src.contains(h), "{h}");
    }
}

#[test]
fn github_final_drafts_uploads_verifies_then_publishes() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 0, "{}", r.text);
    // The target checks use GitHub's paths.
    assert!(
        r.text.contains(&format!(
            "a real run checks GET https://api.github.com{GH_REPO}/git/commits/{FAKE_SHA} (anonymous)"
        )),
        "{}",
        r.text
    );
    assert!(
        r.text.contains(&format!(
            "GET https://api.github.com{GH_REPO}/branches/e1-public)"
        )),
        "{}",
        r.text
    );
    assert!(
        r.text.contains(&format!(
            "a real run checks GET https://api.github.com{GH_REPO}/git/ref/tags/v2.0.0 (a tag v2.0.0 that exists must point at the target)"
        )),
        "{}",
        r.text
    );
    let post_line = format!("DRYRUN: POST {GH_REPO}/releases ");
    let post = r.lines_with(&post_line);
    assert_eq!(post.len(), 1, "{}", r.text);
    assert!(
        post[0].contains("{\"draft\":true,\"prerelease\":false,\"tag_name\":\"v2.0.0\""),
        "{}",
        post[0]
    );
    let create = r.text.find(&post_line).unwrap();
    let mut last_upload = 0;
    for (name, kind) in [
        ("DejaVu-Setup-2.0.0.exe", "application/octet-stream"),
        ("DejaVu-Setup-2.0.0.exe.sha256", "text/plain"),
        ("THIRD-PARTY-NOTICES.txt", "text/plain"),
    ] {
        // Uploads go to GitHub's upload host, with the file's Content-Type.
        let line =
            format!("DRYRUN: POST {GH_UPLOADS}/<id>/assets?name={name} Content-Type {kind}, ");
        assert_eq!(r.lines_with(&line).len(), 1, "{name}\n{}", r.text);
        let at = r.text.find(&line).unwrap();
        assert!(create < at, "{}", r.text);
        last_upload = last_upload.max(at);
    }
    assert!(!r.text.contains("assets?name=DejaVu.exe"));
    let verify = r
        .text
        .find(&format!("DRYRUN: GET {GH_REPO}/releases/<id> (verify every asset name, byte size and upload state"))
        .expect("a verify line");
    let publish_line = format!(
        "DRYRUN: PATCH {GH_REPO}/releases/<id> {{\"draft\":false,\"make_latest\":\"true\"}}"
    );
    let publish = r.text.find(&publish_line).expect("a publish line");
    assert!(last_upload < verify && verify < publish, "{}", r.text);
    // Nothing but the publish is patched, and nothing is deleted on a fresh tag.
    assert_eq!(r.lines_with("DRYRUN: PATCH").len(), 1, "{}", r.text);
    assert!(!r.text.contains("DRYRUN: DELETE"), "{}", r.text);
    assert!(!r.text.contains("DRYRUN: PUT"), "{}", r.text);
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
fn github_beta_is_a_prerelease() {
    let mut s = Sandbox::new();
    s.cargo_text(
        "[workspace.package]
version = \"2.0.0-beta.2\"
",
    );
    let r = s.run("v2.0.0-beta.2");
    assert_eq!(r.code, 0, "{}", r.text);
    let post = r.lines_with(&format!("DRYRUN: POST {GH_REPO}/releases "));
    assert_eq!(post.len(), 1, "{}", r.text);
    assert!(post[0].contains("\"draft\":true"), "{}", post[0]);
    assert!(post[0].contains("\"prerelease\":true"), "{}", post[0]);
    assert!(
        r.text.contains(&format!(
            "DRYRUN: POST {GH_UPLOADS}/<id>/assets?name=DejaVu-Setup-2.0.0-beta.2.exe Content-Type application/octet-stream, "
        )),
        "{}",
        r.text
    );
    assert!(
        r.text
            .contains("DRYRUN: newest final after publish: (none in the list)"),
        "{}",
        r.text
    );
}

#[test]
fn github_published_tag_refused() {
    // A published final and a published prerelease both hold the tag.
    for pre in [false, true] {
        let s = Sandbox::new();
        s.notes("v2.0.0", NOTES);
        s.releases(&json!([
            github_release(7, "v2.0.0", false, pre),
            github_release(6, "v1.5.2", false, false)
        ]));
        let r = s.run("v2.0.0");
        assert_eq!(r.code, 8, "{pre}\n{}", r.text);
        assert!(
            r.text.contains(
                "tag v2.0.0 already has a published release: https://github.com/blancodagoat/DejaVu/releases/tag/v2.0.0"
            ),
            "{}",
            r.text
        );
        assert!(!r.has_write_line(), "{}", r.text);
    }
    // A draft left by a failed run is reused: its assets go (by asset id, GitHub's path), then
    // it is patched, filled and published.
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let mut draft = github_release(7, "v2.0.0", true, false);
    draft["assets"] = json!([
        {"id": 900, "name": "DejaVu-Setup-2.0.0.exe", "size": 1},
        {"id": 901, "name": "THIRD-PARTY-NOTICES.txt", "size": 2}
    ]);
    s.releases(&json!([draft]));
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(
        r.text.contains("reuse draft release 7 for v2.0.0"),
        "{}",
        r.text
    );
    let d900 = r
        .text
        .find(&format!(
            "DRYRUN: DELETE {GH_REPO}/releases/assets/900 (DejaVu-Setup-2.0.0.exe)"
        ))
        .expect("delete 900");
    let d901 = r
        .text
        .find(&format!(
            "DRYRUN: DELETE {GH_REPO}/releases/assets/901 (THIRD-PARTY-NOTICES.txt)"
        ))
        .expect("delete 901");
    let patch = r
        .text
        .find(&format!(
            "DRYRUN: PATCH {GH_REPO}/releases/7 {{\"draft\":true"
        ))
        .expect("a PATCH of the draft");
    let upload = r
        .text
        .find(&format!("DRYRUN: POST {GH_UPLOADS}/7/assets?name="))
        .expect("uploads to the draft");
    let publish = r
        .text
        .find(&format!(
            "DRYRUN: PATCH {GH_REPO}/releases/7 {{\"draft\":false,\"make_latest\":\"true\"}}"
        ))
        .expect("the publish");
    assert!(
        d900 < patch && d901 < patch && patch < upload && upload < publish,
        "{}",
        r.text
    );
    assert!(
        !r.text
            .contains(&format!("DRYRUN: POST {GH_REPO}/releases ")),
        "{}",
        r.text
    );
}

#[test]
fn github_fixture_has_the_github_shape() {
    let list: Vec<Value> = serde_json::from_str(GITHUB_FIXTURE).unwrap();
    let tags: Vec<&str> = list
        .iter()
        .map(|r| r["tag_name"].as_str().unwrap())
        .collect();
    assert_eq!(
        tags,
        [
            "v2.0.1",
            "v2.0.0",
            "v2.0.0-beta.2",
            "v2.0.0-beta.1",
            "v1.5.2",
            "v1.5.1",
            "v1.5.0",
        ]
    );
    for r in &list {
        for field in [
            "id",
            "tag_name",
            "name",
            "draft",
            "prerelease",
            "html_url",
            "upload_url",
            "assets",
        ] {
            assert!(r.get(field).is_some(), "{field} in {}", r["tag_name"]);
        }
        for field in ["_links", "upcoming_release", "released_at"] {
            assert!(r.get(field).is_none(), "{field} in {}", r["tag_name"]);
        }
        for a in r["assets"].as_array().unwrap() {
            for field in ["id", "name", "size", "state", "content_type", "digest"] {
                assert!(a.get(field).is_some(), "{field} in {}", r["tag_name"]);
            }
        }
    }
    assert_eq!(list[0]["draft"], true);
    assert_eq!(list[2]["prerelease"], true);
}

#[test]
fn github_fixture_dry_runs() {
    // The published v2.0.0 in the fixture holds its tag.
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    fs::write(&s.releases, GITHUB_FIXTURE).unwrap();
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 8, "{}", r.text);
    assert!(
        r.text.contains(
            "already has a published release: https://github.com/blancodagoat/DejaVu/releases/tag/v2.0.0"
        ),
        "{}",
        r.text
    );
    assert!(!r.has_write_line(), "{}", r.text);

    // Its draft v2.0.1 is reused: its three assets go first.
    let mut s = Sandbox::new();
    s.notes("v2.0.1", NOTES);
    s.cargo_text(
        "[workspace.package]
version = \"2.0.1\"
",
    );
    fs::write(&s.releases, GITHUB_FIXTURE).unwrap();
    let r = s.run("v2.0.1");
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(
        r.text.contains("reuse draft release 260000001 for v2.0.1"),
        "{}",
        r.text
    );
    assert_eq!(
        r.lines_with(&format!("DRYRUN: DELETE {GH_REPO}/releases/assets/"))
            .len(),
        3,
        "{}",
        r.text
    );
    assert!(
        r.text
            .contains("DRYRUN: newest final after publish: v2.0.1"),
        "{}",
        r.text
    );
}

#[test]
fn github_window_warning() {
    let mut s = Sandbox::new();
    // Nine newer prereleases and drafts plus the new beta: ten newer than v1.5.2.
    let mut list: Vec<Value> = (0..9)
        .map(|n| github_release(100 + n, &format!("v2.0.0-rc.{n}"), n % 3 == 0, n % 3 != 0))
        .collect();
    list.push(github_release(1, "v1.5.2", false, false));
    s.releases(&json!(list));
    s.cargo_text(
        "[workspace.package]
version = \"2.0.0-beta.9\"
",
    );
    let r = s.run("v2.0.0-beta.9");
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(
        r.text.contains("newest final after publish: v1.5.2"),
        "{}",
        r.text
    );
    assert!(r.text.contains("DRYRUN: WARNING"), "{}", r.text);
    assert!(
        r.text.contains("update checks read ?per_page=10"),
        "{}",
        r.text
    );
    // A draft or prerelease v9.0.0 is not a final.
    for (draft, pre) in [(true, false), (false, true)] {
        s.releases(&json!([
            github_release(9, "v9.0.0", draft, pre),
            github_release(1, "v1.5.2", false, false)
        ]));
        let r = s.run("v2.0.0-beta.9");
        assert!(
            r.text.contains("newest final after publish: v1.5.2"),
            "{}",
            r.text
        );
        assert!(!r.text.contains("DRYRUN: WARNING"), "{}", r.text);
    }
}

#[test]
fn unknown_forge_refused() {
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    // GitLab is no longer a forge; names are case-sensitive.
    for forge in ["gitlab", "GitHub", "Forgejo"] {
        let r = s.run_on(forge, "v2.0.0");
        assert_eq!(r.code, 2, "{forge}\n{}", r.text);
        assert!(
            r.text.contains(&format!(
                "unknown -Forge: {forge} (expected github or forgejo)"
            )),
            "{}",
            r.text
        );
        assert!(!r.has_write_line());
        assert!(s.out_names().is_empty());
    }
}

#[test]
fn real_run_reads_the_token_of_its_forge_only() {
    for (forge, other) in [
        ("github", "FORGEJO_TOKEN"),
        ("github", "GITLAB_TOKEN"),
        ("forgejo", "GITHUB_TOKEN"),
    ] {
        let s = Sandbox::new();
        s.notes("v2.0.0", NOTES);
        let mut c = s.real_command_on(forge, "http://127.0.0.1:9");
        // Only another token is set.
        c.env_remove(token_var(forge))
            .env(other, "dummy-not-a-token")
            .args(["-Target", FAKE_SHA]);
        let r = Run::of(c);
        assert_eq!(r.code, 9, "{forge} {other}\n{}", r.text);
        assert!(
            r.text.contains(&format!("{} is not set", token_var(forge))),
            "{}",
            r.text
        );
    }
    // The token comes from the environment only: no parameter takes it.
    let src = fs::read_to_string(script()).unwrap();
    assert!(src.contains("[Environment]::GetEnvironmentVariable($TokenName)"));
    assert!(
        !src.to_lowercase().contains("[string]$token"),
        "a -Token parameter"
    );
    assert!(!src.contains(".env"), "reads a .env file");
}

// ---------------------------------------------------------------- a GitHub stub on 127.0.0.1

/// One request the stub saw. `auth` is "none", "bearer" or "other".
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    auth: String,
    /// Every header line but Authorization, lowercased and trimmed.
    headers: Vec<String>,
    body: Vec<u8>,
}

impl Seen {
    fn line(&self) -> String {
        format!("{} {} auth={}", self.method, self.path, self.auth)
    }

    fn header(&self, name: &str) -> Option<&str> {
        let prefix = format!("{}:", name.to_ascii_lowercase());
        self.headers
            .iter()
            .find(|h| h.starts_with(&prefix))
            .map(|h| h[prefix.len()..].trim())
    }
}

type Handler = Box<dyn FnMut(&Seen) -> (u16, String) + Send>;

/// A tiny HTTP/1.1 server on 127.0.0.1 that answers with `handler` and logs every request.
/// It answers `Expect: 100-continue`, so an upload of any size gets through.
struct HttpStub {
    base: String,
    seen: std::sync::Arc<std::sync::Mutex<Vec<Seen>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    port: u16,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HttpStub {
    fn new(mut handler: Handler) -> HttpStub {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen2, stop2) = (seen.clone(), stop.clone());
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
                let mut auth = "none".to_string();
                let mut headers = Vec::new();
                let mut len = 0usize;
                let mut expect = false;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    let lower = h.trim().to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("authorization:") {
                        auth = if v.trim().starts_with("bearer ") {
                            "bearer".into()
                        } else {
                            "other".into()
                        };
                        continue;
                    }
                    if lower.starts_with("expect:") && lower.contains("100-continue") {
                        expect = true;
                    }
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    headers.push(lower);
                }
                if expect {
                    let _ = conn.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let mut parts = first.split_whitespace();
                let q = Seen {
                    method: parts.next().unwrap_or("").to_string(),
                    path: parts.next().unwrap_or("").to_string(),
                    auth,
                    headers,
                    body,
                };
                let (status, text) = handler(&q);
                seen2.lock().unwrap_or_else(|e| e.into_inner()).push(q);
                let _ = write!(
                    conn,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
            }
        });
        HttpStub {
            base: format!("http://127.0.0.1:{port}"),
            seen,
            stop,
            port,
            thread: Some(thread),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn lines(&self) -> Vec<String> {
        self.seen().iter().map(Seen::line).collect()
    }
}

impl Drop for HttpStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// FIPS 180-4 SHA-256, lowercase hex (the stub reports what GitHub would compute).
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, c) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

#[test]
fn stub_sha256_matches_known_digests() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    // Two blocks.
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

/// How the GitHub stub answers.
#[derive(Clone, Default)]
struct GitHub {
    commit_status: Option<u16>,
    branch_tip: Option<String>,
    /// The commit an existing tag v2.0.0 names; None for no such tag.
    tag_at: Option<String>,
    /// The tag is annotated: its ref names a tag object that names the commit.
    annotated: bool,
    /// A draft v2.0.0 left by a failed run (id 42, one stale asset 900).
    leftover_draft: bool,
    /// Report the first uploaded file one byte longer than it was sent.
    wrong_size: bool,
    /// Report the first uploaded file with its size right but another digest.
    wrong_digest: bool,
    /// Leave the digest out of the asset list.
    no_digest: bool,
    /// Report the first uploaded file as still "starter", not "uploaded".
    not_uploaded: bool,
    /// The ?per_page=10 list (default: none).
    list: Option<String>,
    /// The tag /releases/latest names (default: v2.0.0).
    latest: Option<String>,
}

const TAG_OBJECT: &str = "aaaabbbbccccddddeeeeffff0000111122223333";

fn github_stub(cfg: GitHub) -> HttpStub {
    let mut files: Vec<(String, usize, String)> = Vec::new();
    HttpStub::new(Box::new(move |q: &Seen| {
        let (m, p) = (q.method.as_str(), q.path.as_str());
        let ok = |t: &str| (200, t.to_string());
        let not_found = || (404, "{\"message\":\"Not Found\"}".to_string());
        let release_id = p
            .strip_prefix("/repos/blancodagoat/DejaVu/releases/")
            .filter(|rest| rest.bytes().all(|b| b.is_ascii_digit()) && !rest.is_empty());
        if m == "GET" && p.contains("/git/commits/") {
            (cfg.commit_status.unwrap_or(200), "{\"sha\":\"x\"}".into())
        } else if m == "GET" && p.contains("/branches/") {
            match &cfg.branch_tip {
                Some(sha) => ok(&format!(
                    "{{\"name\":\"b\",\"commit\":{{\"sha\":\"{sha}\"}}}}"
                )),
                None => not_found(),
            }
        } else if m == "GET" && p.contains("/git/ref/tags/") {
            match &cfg.tag_at {
                Some(_) if cfg.annotated => ok(&format!(
                    "{{\"ref\":\"refs/tags/v2.0.0\",\"object\":{{\"type\":\"tag\",\"sha\":\"{TAG_OBJECT}\"}}}}"
                )),
                Some(sha) => ok(&format!(
                    "{{\"ref\":\"refs/tags/v2.0.0\",\"object\":{{\"type\":\"commit\",\"sha\":\"{sha}\"}}}}"
                )),
                None => not_found(),
            }
        } else if m == "GET" && p.ends_with(&format!("/git/tags/{TAG_OBJECT}")) {
            match &cfg.tag_at {
                Some(sha) => ok(&format!(
                    "{{\"tag\":\"v2.0.0\",\"object\":{{\"type\":\"commit\",\"sha\":\"{sha}\"}}}}"
                )),
                None => not_found(),
            }
        } else if m == "GET" && p.contains("/releases/tags/") {
            // GitHub never answers a draft here.
            not_found()
        } else if m == "GET" && p.ends_with("/releases/latest") {
            let tag = cfg.latest.clone().unwrap_or_else(|| "v2.0.0".into());
            ok(&json!({"id": 1, "tag_name": tag}).to_string())
        } else if m == "GET" && p.ends_with("/releases?per_page=10") {
            ok(cfg.list.as_deref().unwrap_or("[]"))
        } else if m == "GET" && p.ends_with("/releases?per_page=100") {
            if cfg.leftover_draft {
                ok(
                    r#"[{"id":42,"tag_name":"v2.0.0","draft":true,"prerelease":false,"html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/untagged-1","assets":[{"id":900,"name":"DejaVu-Setup-2.0.0.exe","size":1,"state":"uploaded"}]}]"#,
                )
            } else {
                ok("[]")
            }
        } else if m == "DELETE" && p.ends_with("/releases/assets/900") {
            (204, String::new())
        } else if m == "POST" && p == "/repos/blancodagoat/DejaVu/releases" {
            (201, "{\"id\":1,\"draft\":true,\"assets\":[]}".into())
        } else if m == "PATCH" && release_id.is_some() {
            let body = String::from_utf8_lossy(&q.body);
            if body.starts_with("{\"draft\":false") {
                ok(
                    "{\"id\":1,\"draft\":false,\"html_url\":\"https://github.example/blancodagoat/DejaVu/releases/tag/v2.0.0\"}",
                )
            } else {
                ok("{\"id\":42,\"draft\":true}")
            }
        } else if m == "POST" && p.contains("/assets?name=") {
            files.push((
                p.rsplit("?name=").next().unwrap().to_string(),
                q.body.len(),
                sha256_hex(&q.body),
            ));
            (201, "{\"id\":5000,\"state\":\"uploaded\"}".into())
        } else if m == "GET" && release_id.is_some() {
            let assets: Vec<Value> = files
                .iter()
                .enumerate()
                .map(|(i, (name, size, sha))| {
                    let first = i == 0;
                    let size = if cfg.wrong_size && first {
                        size + 1
                    } else {
                        *size
                    };
                    let sha = if cfg.wrong_digest && first {
                        sha256_hex(b"something else")
                    } else {
                        sha.clone()
                    };
                    let state = if cfg.not_uploaded && first {
                        "starter"
                    } else {
                        "uploaded"
                    };
                    let mut a = json!({"id": 5000 + i, "name": name, "size": size, "state": state});
                    if !cfg.no_digest {
                        a["digest"] = json!(format!("sha256:{sha}"));
                    }
                    a
                })
                .collect();
            ok(&json!({"id": 1, "draft": true, "assets": assets}).to_string())
        } else {
            (500, "{\"message\":\"unexpected\"}".into())
        }
    }))
}

fn writes(lines: &[String]) -> Vec<&String> {
    lines.iter().filter(|l| !l.starts_with("GET ")).collect()
}

#[test]
fn github_real_run_refuses_unknown_target() {
    let stub = github_stub(GitHub {
        commit_status: Some(404),
        ..GitHub::default()
    });
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let mut c = s.real_command_on("github", &stub.base);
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
    assert_eq!(
        stub.lines(),
        [format!("GET {GH_REPO}/git/commits/{FAKE_SHA} auth=none")]
    );
    assert!(s.out_names().is_empty());
}

#[test]
fn github_real_run_checks_the_remote_branch_without_the_ref() {
    for (tip, code) in [
        (Some(FAKE_SHA), 5),
        (Some("fedcba9876543210fedcba9876543210fedcba98"), 12),
        (None, 12),
    ] {
        let stub = github_stub(GitHub {
            branch_tip: tip.map(str::to_string),
            ..GitHub::default()
        });
        let s = Sandbox::new();
        s.notes("v2.0.0", NOTES);
        let mut c = s.real_command_on("github", &stub.base);
        c.args(["-Target", FAKE_SHA, "-PublicBranch", NO_REF]);
        let r = Run::of(c);
        assert_eq!(r.code, code, "{tip:?}\n{}", r.text);
        assert_eq!(
            stub.lines(),
            [
                format!("GET {GH_REPO}/git/commits/{FAKE_SHA} auth=none"),
                format!("GET {GH_REPO}/branches/{NO_REF} auth=none"),
            ],
            "{}",
            r.text
        );
        if code == 5 {
            // GitHub names the tip commit.sha, not Forgejo's commit.id.
            assert!(
                r.text.contains(&format!(
                    "target {FAKE_SHA} is on blancodagoat/DejaVu and is the tip of {NO_REF} there"
                )),
                "{}",
                r.text
            );
        }
        // GitHub's headers go with every call, anonymous ones too.
        for q in stub.seen() {
            assert_eq!(q.header("accept"), Some("application/vnd.github+json"));
            assert_eq!(q.header("x-github-api-version"), Some("2022-11-28"));
            assert_eq!(q.header("user-agent"), Some("dejavu-release"));
        }
    }
}

/// A copy of a small system exe whose only resource is a version block with ProductVersion
/// `version`, so a real run gets past the setup's version check against a stub.
fn stamped_setup(dir: &Path, version: &str) -> PathBuf {
    let sys = std::env::var("SystemRoot").unwrap();
    let to = dir.join("DejaVu-Setup-stamped.exe");
    fs::copy(Path::new(&sys).join(r"System32\whoami.exe"), &to).unwrap();
    let ps1 = dir.join("stamp.ps1");
    fs::write(&ps1, STAMP_PS1).unwrap();
    let o = Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&ps1)
        .arg(&to)
        .arg(version)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(o.status.success(), "stamp: {text}");
    assert_eq!(text.trim(), version, "the stamped ProductVersion");
    to
}

const STAMP_PS1: &str = r#"param([string]$Path, [string]$Version)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Text;
using System.Runtime.InteropServices;
public static class VerStamp {
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern IntPtr BeginUpdateResource(string file, bool deleteExisting);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool UpdateResource(IntPtr h, IntPtr type, IntPtr name, ushort lang, byte[] data, uint size);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool EndUpdateResource(IntPtr h, bool discard);
    static void Pad(MemoryStream m) { while (m.Length % 4 != 0) m.WriteByte(0); }
    static byte[] Block(string key, byte[] value, int valueLen, int type, byte[][] children) {
        MemoryStream m = new MemoryStream();
        BinaryWriter w = new BinaryWriter(m);
        w.Write((ushort)0); w.Write((ushort)valueLen); w.Write((ushort)type);
        w.Write(Encoding.Unicode.GetBytes(key + "\0"));
        if (value != null) { Pad(m); w.Write(value); }
        foreach (byte[] c in children) { Pad(m); w.Write(c); }
        w.Flush();
        byte[] b = m.ToArray();
        BitConverter.GetBytes((ushort)b.Length).CopyTo(b, 0);
        return b;
    }
    static byte[] Str(string key, string text) {
        return Block(key, Encoding.Unicode.GetBytes(text + "\0"), text.Length + 1, 1, new byte[0][]);
    }
    public static void Stamp(string path, string version) {
        MemoryStream f = new MemoryStream();
        BinaryWriter w = new BinaryWriter(f);
        uint[] fixedInfo = { 0xFEEF04BD, 0x00010000, 0x00020000, 0, 0x00020000, 0, 0x3F, 0, 0x40004, 1, 0, 0, 0 };
        foreach (uint u in fixedInfo) w.Write(u);
        w.Flush();
        byte[] strings = Block("040904B0", null, 0, 1, new byte[][] { Str("ProductVersion", version), Str("FileVersion", version) });
        byte[] sfi = Block("StringFileInfo", null, 0, 1, new byte[][] { strings });
        byte[] vfi = Block("VarFileInfo", null, 0, 1, new byte[][] { Block("Translation", new byte[] { 0x09, 0x04, 0xB0, 0x04 }, 4, 0, new byte[0][]) });
        byte[] root = Block("VS_VERSION_INFO", f.ToArray(), 52, 0, new byte[][] { sfi, vfi });
        IntPtr h = BeginUpdateResource(path, true);
        if (h == IntPtr.Zero) throw new Exception("BeginUpdateResource " + Marshal.GetLastWin32Error());
        if (!UpdateResource(h, (IntPtr)16, (IntPtr)1, 0x0409, root, (uint)root.Length)) throw new Exception("UpdateResource " + Marshal.GetLastWin32Error());
        if (!EndUpdateResource(h, false)) throw new Exception("EndUpdateResource " + Marshal.GetLastWin32Error());
    }
}
'@
[VerStamp]::Stamp($Path, $Version)
[Console]::Out.Write((Get-Item -LiteralPath $Path).VersionInfo.ProductVersion)
"#;

/// A real GitHub run that passes every check before the writes: a setup stamped 2.0.0, the
/// final Cargo.toml, notes, -Target HEAD and -PublicBranch HEAD (a local ref at HEAD). Uploads
/// go to the stub's /uploads, standing in for uploads.github.com.
fn github_full_run(cfg: GitHub) -> (Run, HttpStub, Sandbox) {
    github_full_run_with(cfg, true)
}

fn github_full_run_with(cfg: GitHub, upload_api: bool) -> (Run, HttpStub, Sandbox) {
    let stub = github_stub(cfg);
    let mut s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    s.setup = stamped_setup(&s.root, "2.0.0");
    let head = head_sha();
    let mut c = s.real_command_on("github", &stub.base);
    c.args(["-Target", &head, "-PublicBranch", "HEAD"]);
    if upload_api {
        c.arg("-UploadApi").arg(format!("{}/uploads", stub.base));
    }
    let r = Run::of(c);
    (r, stub, s)
}

const ASSET_NAMES: [&str; 3] = [
    "DejaVu-Setup-2.0.0.exe",
    "DejaVu-Setup-2.0.0.exe.sha256",
    "THIRD-PARTY-NOTICES.txt",
];

#[test]
fn github_real_run_drafts_uploads_verifies_then_publishes() {
    let head = head_sha();
    let (r, stub, s) = github_full_run(GitHub::default());
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(
        r.text
            .contains("published: https://github.example/blancodagoat/DejaVu/releases/tag/v2.0.0"),
        "{}",
        r.text
    );
    let up = format!("/uploads{GH_REPO}/releases/1/assets?name=");
    assert_eq!(
        stub.lines(),
        [
            format!("GET {GH_REPO}/git/commits/{head} auth=none"),
            format!("GET {GH_REPO}/releases/tags/v2.0.0 auth=bearer"),
            format!("GET {GH_REPO}/git/ref/tags/v2.0.0 auth=bearer"),
            format!("GET {GH_REPO}/releases?per_page=10 auth=bearer"),
            format!("GET {GH_REPO}/releases?per_page=100 auth=bearer"),
            format!("POST {GH_REPO}/releases auth=bearer"),
            format!("POST {up}DejaVu-Setup-2.0.0.exe auth=bearer"),
            format!("POST {up}DejaVu-Setup-2.0.0.exe.sha256 auth=bearer"),
            format!("POST {up}THIRD-PARTY-NOTICES.txt auth=bearer"),
            format!("GET {GH_REPO}/releases/1 auth=bearer"),
            format!("PATCH {GH_REPO}/releases/1 auth=bearer"),
            format!("GET {GH_REPO}/releases/latest auth=bearer"),
        ],
        "{}",
        r.text
    );
    // The dummy token never shows in the output.
    assert!(!r.text.contains("dummy-not-a-token"), "{}", r.text);
    let seen = stub.seen();
    for q in &seen {
        assert_eq!(
            q.header("accept"),
            Some("application/vnd.github+json"),
            "{}",
            q.line()
        );
        assert_eq!(
            q.header("x-github-api-version"),
            Some("2022-11-28"),
            "{}",
            q.line()
        );
        assert_eq!(
            q.header("user-agent"),
            Some("dejavu-release"),
            "{}",
            q.line()
        );
    }
    // The draft: a final, with the notes, at the target.
    let body: Value = serde_json::from_slice(&seen[5].body).unwrap();
    assert_eq!(seen[5].header("content-type"), Some("application/json"));
    assert_eq!(body["draft"], true);
    assert_eq!(body["prerelease"], false);
    assert_eq!(body["tag_name"], "v2.0.0");
    assert_eq!(body["target_commitish"], head.as_str());
    assert_eq!(body["name"], "DejaVu 2.0.0");
    assert_eq!(body["body"], NOTES);
    // Each upload carries the file itself, raw, with its Content-Type.
    let setup_len = fs::metadata(s.out.join("DejaVu-Setup-2.0.0.exe"))
        .unwrap()
        .len();
    assert_eq!(seen[6].body.len() as u64, setup_len);
    assert_eq!(
        seen[6].header("content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(
        seen[7].body,
        fs::read(s.out.join("DejaVu-Setup-2.0.0.exe.sha256")).unwrap()
    );
    assert_eq!(seen[7].header("content-type"), Some("text/plain"));
    assert_eq!(seen[8].body, b"notices\n");
    assert_eq!(seen[8].header("content-type"), Some("text/plain"));
    // The publish is the last call, and only flips draft.
    // The publish flips draft and takes Latest (a final, the newest one); then Latest is read back.
    assert_eq!(seen[10].body, b"{\"draft\":false,\"make_latest\":\"true\"}");
    assert!(r.text.contains("v2.0.0 is GitHub's Latest"), "{}", r.text);
}

#[test]
fn github_real_run_uploads_to_api_when_no_upload_host_is_named() {
    // A custom -Api without -UploadApi: the token never goes to uploads.github.com.
    let (r, stub, _s) = github_full_run_with(GitHub::default(), false);
    assert_eq!(r.code, 0, "{}", r.text);
    let uploads: Vec<String> = stub
        .lines()
        .into_iter()
        .filter(|l| l.contains("/assets?name="))
        .collect();
    assert_eq!(
        uploads,
        ASSET_NAMES
            .iter()
            .map(|n| format!("POST {GH_REPO}/releases/1/assets?name={n} auth=bearer"))
            .collect::<Vec<_>>()
    );
}

#[test]
fn github_real_run_reuses_a_leftover_draft() {
    let (r, stub, _s) = github_full_run(GitHub {
        leftover_draft: true,
        ..GitHub::default()
    });
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(
        r.text.contains("reuse draft release 42 for v2.0.0"),
        "{}",
        r.text
    );
    let w = stub.lines();
    let w = writes(&w);
    let up = format!("/uploads{GH_REPO}/releases/42/assets?name=");
    assert_eq!(
        w,
        [
            &format!("DELETE {GH_REPO}/releases/assets/900 auth=bearer"),
            &format!("PATCH {GH_REPO}/releases/42 auth=bearer"),
            &format!("POST {up}DejaVu-Setup-2.0.0.exe auth=bearer"),
            &format!("POST {up}DejaVu-Setup-2.0.0.exe.sha256 auth=bearer"),
            &format!("POST {up}THIRD-PARTY-NOTICES.txt auth=bearer"),
            &format!("PATCH {GH_REPO}/releases/42 auth=bearer"),
        ],
        "{}",
        r.text
    );
    // No second draft.
    assert!(
        !stub
            .lines()
            .iter()
            .any(|l| l.starts_with(&format!("POST {GH_REPO}/releases ")))
    );
}

/// The body of the publish PATCH, the one that sets draft false.
fn published_body(stub: &HttpStub) -> Vec<u8> {
    stub.seen()
        .into_iter()
        .filter(|q| q.method == "PATCH" && q.body.starts_with(b"{\"draft\":false"))
        .map(|q| q.body)
        .next_back()
        .expect("a publish PATCH")
}

/// The draft is never published: no PATCH that sets draft false.
fn assert_unpublished(stub: &HttpStub) {
    for q in stub.seen() {
        assert!(
            !(q.method == "PATCH" && q.body.starts_with(b"{\"draft\":false")),
            "{:?}",
            stub.lines()
        );
    }
}

#[test]
fn github_real_run_leaves_the_draft_when_a_file_differs() {
    let (r, stub, _s) = github_full_run(GitHub {
        wrong_size: true,
        ..GitHub::default()
    });
    assert_eq!(r.code, 10, "{}", r.text);
    assert!(
        r.text.contains(
            "verification failed: DejaVu-Setup-2.0.0.exe is missing or has the wrong size on the draft; the draft 1 is left unpublished"
        ),
        "{}",
        r.text
    );
    assert_unpublished(&stub);

    let (r, stub, _s) = github_full_run(GitHub {
        not_uploaded: true,
        ..GitHub::default()
    });
    assert_eq!(r.code, 10, "{}", r.text);
    assert!(
        r.text.contains(
            "verification failed: DejaVu-Setup-2.0.0.exe is in state 'starter', not uploaded"
        ),
        "{}",
        r.text
    );
    assert_unpublished(&stub);
}

#[test]
fn github_real_run_checks_the_digest_when_given() {
    // Same size, other bytes: the digest catches it.
    let (r, stub, _s) = github_full_run(GitHub {
        wrong_digest: true,
        ..GitHub::default()
    });
    assert_eq!(r.code, 10, "{}", r.text);
    assert!(
        r.text.contains(&format!(
            "verification failed: DejaVu-Setup-2.0.0.exe has the digest sha256:{}, not sha256:",
            sha256_hex(b"something else")
        )),
        "{}",
        r.text
    );
    assert_unpublished(&stub);
    // No digest in the answer: names, sizes and states still decide.
    let (r, stub, _s) = github_full_run(GitHub {
        no_digest: true,
        ..GitHub::default()
    });
    assert_eq!(r.code, 0, "{}", r.text);
    assert_eq!(
        published_body(&stub),
        b"{\"draft\":false,\"make_latest\":\"true\"}"
    );
}

#[test]
fn github_real_run_refuses_a_tag_at_another_commit() {
    let other = "fedcba9876543210fedcba9876543210fedcba98";
    for annotated in [false, true] {
        let (r, stub, _s) = github_full_run(GitHub {
            tag_at: Some(other.into()),
            annotated,
            ..GitHub::default()
        });
        assert_eq!(r.code, 13, "{annotated}\n{}", r.text);
        assert!(
            r.text.contains(&format!(
                "tag v2.0.0 already exists on blancodagoat/DejaVu at {other}, not at the target"
            )),
            "{}",
            r.text
        );
        assert!(writes(&stub.lines()).is_empty(), "{:?}", stub.lines());
        if annotated {
            // The tag object is followed to its commit.
            assert!(
                stub.lines()
                    .contains(&format!("GET {GH_REPO}/git/tags/{TAG_OBJECT} auth=bearer")),
                "{:?}",
                stub.lines()
            );
        }
    }

    // A tag already at the target is fine, annotated or not.
    for annotated in [false, true] {
        let (r, stub, _s) = github_full_run(GitHub {
            tag_at: Some(head_sha()),
            annotated,
            ..GitHub::default()
        });
        assert_eq!(r.code, 0, "{annotated}\n{}", r.text);
        assert!(
            r.text
                .contains("tag v2.0.0 exists on blancodagoat/DejaVu at the target"),
            "{}",
            r.text
        );
        assert_eq!(
            published_body(&stub),
            b"{\"draft\":false,\"make_latest\":\"true\"}"
        );
    }
}

/// The publish line of a GitHub dry run.
fn dry_publish_line(r: &Run) -> String {
    let lines = r.lines_with(&format!("DRYRUN: PATCH {GH_REPO}/releases/"));
    lines
        .into_iter()
        .rfind(|l| l.contains("{\"draft\":false"))
        .expect("a publish line")
        .to_string()
}

#[test]
fn github_latest_goes_only_to_the_newest_final() {
    // A final on top of older releases takes Latest.
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    s.releases(&json!([github_release(1, "v1.5.2", false, false)]));
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(
        dry_publish_line(&r).ends_with("{\"draft\":false,\"make_latest\":\"true\"}"),
        "{}",
        r.text
    );

    // A hotfix below a newer final does not: v2.0.0 after v2.1.0.
    s.releases(&json!([
        github_release(2, "v2.1.0", false, false),
        github_release(1, "v1.5.2", false, false)
    ]));
    let r = s.run("v2.0.0");
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(
        dry_publish_line(&r).ends_with("{\"draft\":false,\"make_latest\":\"false\"}"),
        "{}",
        r.text
    );

    // A beta never does, even with nothing else in the list.
    let mut s = Sandbox::new();
    s.cargo_text(
        "[workspace.package]
version = \"2.0.0-beta.2\"
",
    );
    let r = s.run("v2.0.0-beta.2");
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(
        dry_publish_line(&r).ends_with("{\"draft\":false,\"make_latest\":\"false\"}"),
        "{}",
        r.text
    );

    // Forgejo keeps its plain publish body.
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let r = s.run_on("forgejo", "v2.0.0");
    assert_eq!(r.code, 0, "{}", r.text);
    assert_eq!(
        r.lines_with("DRYRUN: PATCH /repos/blancodagoat/DejaVu/releases/<id> ")
            .iter()
            .map(|l| l.trim_end())
            .collect::<Vec<_>>(),
        ["DRYRUN: PATCH /repos/blancodagoat/DejaVu/releases/<id> {\"draft\":false}"],
        "{}",
        r.text
    );
    assert!(!r.text.contains("make_latest"), "{}", r.text);
}

#[test]
fn github_dry_run_says_drafts_need_the_token() {
    // A dry run against the stub, a dummy token in the environment: anonymous GETs only, and
    // no draft lookup, which needs the token.
    let stub = github_stub(GitHub::default());
    let s = Sandbox::new();
    s.notes("v2.0.0", NOTES);
    let mut c = s.real_command_on("github", &stub.base);
    c.args(["-Target", FAKE_SHA, "-DryRun"]);
    let r = Run::of(c);
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(
        r.text.contains(
            "DRYRUN: (a leftover draft for v2.0.0 is only visible with the token; a real run reuses it and deletes its old assets first)"
        ),
        "{}",
        r.text
    );
    let lines = stub.lines();
    assert!(!lines.is_empty(), "{}", r.text);
    for l in &lines {
        assert!(
            l.starts_with("GET ") && l.ends_with(" auth=none"),
            "{lines:?}"
        );
        assert!(!l.contains("per_page=100"), "{lines:?}");
        assert!(!l.contains("/releases/latest"), "{lines:?}");
    }
}

#[test]
fn github_real_run_hotfix_does_not_take_latest() {
    // v2.0.0 published after a v2.1.0 final: make_latest false, and no Latest read-back.
    let list = json!([github_release(2, "v2.1.0", false, false)]).to_string();
    let (r, stub, _s) = github_full_run(GitHub {
        list: Some(list),
        latest: Some("v2.1.0".into()),
        ..GitHub::default()
    });
    assert_eq!(r.code, 0, "{}", r.text);
    assert_eq!(
        published_body(&stub),
        b"{\"draft\":false,\"make_latest\":\"false\"}"
    );
    assert!(
        !stub.lines().iter().any(|l| l.contains("/releases/latest")),
        "{:?}",
        stub.lines()
    );
}

#[test]
fn github_real_run_fails_when_latest_is_another_tag() {
    let (r, stub, _s) = github_full_run(GitHub {
        latest: Some("v1.5.2".into()),
        ..GitHub::default()
    });
    assert_eq!(r.code, 14, "{}", r.text);
    assert!(
        r.text
            .contains("v2.0.0 is published but GitHub's Latest is 'v1.5.2'"),
        "{}",
        r.text
    );
    assert!(
        r.text
            .contains("gh release edit v2.0.0 --repo blancodagoat/DejaVu --latest"),
        "{}",
        r.text
    );
    // It was published first, then Latest was read back as the last call.
    assert_eq!(
        published_body(&stub),
        b"{\"draft\":false,\"make_latest\":\"true\"}"
    );
    assert_eq!(
        stub.lines().last().unwrap(),
        &format!("GET {GH_REPO}/releases/latest auth=bearer")
    );
}

#[test]
#[ignore = "network"]
fn live_github_dry_run() {
    // The default dry run against api.github.com: anonymous GETs only.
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
        .env_remove("FORGEJO_TOKEN")
        .env_remove("GITHUB_TOKEN");
    let r = Run::of(c);
    println!("{}", r.text);
    assert_eq!(r.code, 0, "{}", r.text);
    assert!(r.text.contains(&format!(
        "DRYRUN: GET https://api.github.com{GH_REPO}/releases?per_page=10"
    )));
    assert!(r.text.contains("newest final after publish: v2.0.0"));
}
