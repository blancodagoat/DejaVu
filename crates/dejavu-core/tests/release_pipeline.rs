//! tools/release/release.ps1 rehearsed offline with -DryRun -ReleasesJson (no network, no writes
//! to any remote), plus the Forgejo workflow file.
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

#[test]
fn workflow_file() {
    let path = repo_root().join(".forgejo/workflows/release.yml");
    let y = fs::read_to_string(&path).unwrap();
    assert!(y.contains("tags: ['v2*']"), "{y}");
    assert!(!y.contains("branches"), "triggers on tags only");
    assert!(y.contains("runs-on: dejavu-win-host"));
    assert!(y.contains("tools/installer/build.ps1"));
    assert!(y.contains("tools/release/release.ps1"));
    assert!(y.contains("FORGEJO_TOKEN: ${{ secrets.RELEASE_TOKEN }}"));
    assert!(y.contains("-Tag ${{ github.ref_name }}"));
    let last = y.lines().rev().find(|l| !l.trim().is_empty()).unwrap();
    assert_eq!(last.trim(), "exit $LASTEXITCODE", "{y}");
    assert!(!y.to_lowercase().contains("github.com"));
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
