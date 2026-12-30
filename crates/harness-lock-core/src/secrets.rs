//! Where secret values come from (`specs/secrets.md`).
//!
//! A lock never holds a secret: `pin` writes `${HLOCK_SECRET_…}` placeholders.
//! [`lookup`] finds a placeholder's value, first hit wins:
//!
//! 1. the environment variable of the same name;
//! 2. a reference in the user's secrets file (`~/.config/hlock/secrets.toml`, or
//!    `HLOCK_SECRETS_FILE`): a command to run, another variable, or a file;
//! 3. the OS keychain (macOS `security`, Linux `secret-tool`), service `hlock`,
//!    account `HLOCK_SECRET_…`, filled by `hlock secret set`.
//!
//! The secrets file holds references only; a literal value there is an error.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;

use crate::error::{Error, Result};
use crate::process::{self, Limits};
use crate::profiles::Ctx;

/// The prefix every placeholder variable carries.
pub const PREFIX: &str = "HLOCK_SECRET_";
/// The keychain service hlock stores secrets under.
pub const SERVICE: &str = "hlock";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
const KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(30);
/// The most of a secret command's output read; a longer value is refused.
const MAX_VALUE: usize = 1 << 20;

/// A secret's value and where it came from.
#[derive(Clone)]
pub struct Found {
    pub value: String,
    /// `environment`, `keychain`, or `secrets file (command)` and the like.
    pub source: String,
}

impl std::fmt::Debug for Found {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Found")
            .field("value", &"[REDACTED]")
            .field("source", &self.source)
            .finish()
    }
}

/// `GITHUB_TOKEN` or `HLOCK_SECRET_GITHUB_TOKEN` → `HLOCK_SECRET_GITHUB_TOKEN`.
pub fn full_name(name: &str) -> String {
    let n = name.trim().trim_start_matches('$').trim_start_matches('{').trim_end_matches('}');
    if n.starts_with(PREFIX) {
        n.to_string()
    } else {
        format!("{PREFIX}{n}")
    }
}

/// The user's secrets file.
pub fn secrets_file(ctx: &Ctx) -> PathBuf {
    match ctx.var("HLOCK_SECRETS_FILE") {
        Some(p) => ctx.expand(p, None),
        None => ctx.expand("~/.config/hlock/secrets.toml", None),
    }
}

/// One reference in the secrets file.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reference {
    /// Run with `sh -c`; the value is its trimmed stdout.
    Command(String),
    /// Read another environment variable.
    Env(String),
    /// Read a file (trimmed).
    File(String),
}

impl Reference {
    fn kind(&self) -> &'static str {
        match self {
            Reference::Command(_) => "command",
            Reference::Env(_) => "env",
            Reference::File(_) => "file",
        }
    }
}

/// The references in the secrets file, by full name. A missing file is empty.
pub fn references(ctx: &Ctx) -> Result<BTreeMap<String, Reference>> {
    let path = secrets_file(ctx);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(Error::Profile(format!("{}: {e}", path.display()))),
    };
    let bad = |m: String| Error::Profile(format!("{}: {m}", path.display()));
    let doc: toml::Value = toml::from_str(&text).map_err(|e| bad(e.to_string()))?;
    let Some(table) = doc.get("secrets") else { return Ok(BTreeMap::new()) };
    let table = table.as_table().ok_or_else(|| bad("[secrets] must be a table".into()))?;
    let mut out = BTreeMap::new();
    for (name, v) in table {
        let Some(entry) = v.as_table() else {
            return Err(bad(format!(
                "{name} is a literal value; this file holds references only. Store the value with `hlock secret set {name}`, or reference it: {name} = {{ command = \"…\" }}"
            )));
        };
        let field = |k: &str| entry.get(k).and_then(|x| x.as_str()).map(str::to_string);
        let r = match (field("command"), field("env"), field("file")) {
            (Some(c), None, None) => Reference::Command(c),
            (None, Some(e), None) => Reference::Env(e),
            (None, None, Some(f)) => Reference::File(f),
            _ => return Err(bad(format!("{name} needs exactly one of `command`, `env` or `file`"))),
        };
        out.insert(full_name(name), r);
    }
    Ok(out)
}

// Commands can be slow or prompt (`op read` asks for Touch ID), so each runs once per
// `(cmd, cwd, env)` per process.
type CacheKey = (String, PathBuf, Vec<(String, String)>);
static COMMAND_CACHE: Mutex<BTreeMap<CacheKey, Option<String>>> = Mutex::new(BTreeMap::new());

fn run_command(cmd: &str, ctx: &Ctx) -> Option<String> {
    let key: CacheKey = (
        cmd.to_string(),
        ctx.cwd.clone(),
        ctx.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
    );
    if let Some(hit) = COMMAND_CACHE.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return hit;
    }
    let value = (|| {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]).current_dir(&ctx.cwd).env_clear().envs(&ctx.env).stdin(Stdio::null());
        let out = process::run(c, &Limits { max_bytes: MAX_VALUE, ..Limits::timeout(COMMAND_TIMEOUT) }).ok()?;
        // what it said on stderr (a sign-in hint, an error) is for the user, as before
        if !out.stderr.is_empty() {
            let _ = std::io::stderr().write_all(&out.stderr);
        }
        let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.success && !out.truncated && !v.is_empty()).then_some(v)
    })();
    if let Ok(mut c) = COMMAND_CACHE.lock() {
        c.insert(key, value.clone());
    }
    value
}

fn resolve_reference(r: &Reference, ctx: &Ctx) -> Option<String> {
    match r {
        Reference::Command(c) => run_command(c, ctx),
        Reference::Env(v) => ctx.var(v).map(str::to_string),
        Reference::File(f) => {
            let path = ctx.expand(f, None);
            let bytes = crate::fsutil::read_regular(&path, MAX_VALUE + 1).ok()?;
            if bytes.len() > MAX_VALUE {
                return None;
            }
            String::from_utf8(bytes)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        }
    }
}

/// Find a secret's value. `name` is the placeholder variable (`HLOCK_SECRET_…`).
pub fn lookup(name: &str, ctx: &Ctx) -> Option<Found> {
    let name = full_name(name);
    if let Some(v) = ctx.var(&name) {
        return Some(Found { value: v.to_string(), source: "environment".into() });
    }
    match references(ctx) {
        Ok(m) => {
            if let Some(r) = m.get(&name) {
                return resolve_reference(r, ctx).map(|value| Found { value, source: format!("secrets file ({})", r.kind()) });
            }
        }
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "hlock: warning: {e}");
        }
    }
    keychain_get(&name, ctx).map(|value| Found { value, source: "keychain".into() })
}

/// Where [`lookup`] would find a secret, without running a referenced command.
pub fn locate(name: &str, ctx: &Ctx) -> Option<String> {
    let name = full_name(name);
    if ctx.var(&name).is_some() {
        return Some("environment".into());
    }
    match references(ctx) {
        Ok(m) => {
            if let Some(r) = m.get(&name) {
                return Some(format!("secrets file ({})", r.kind()));
            }
        }
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "hlock: warning: {e}");
        }
    }
    keychain_get(&name, ctx).map(|_| "keychain".into())
}

// --------------------------------------------------------------------------- //
// Keychain
// --------------------------------------------------------------------------- //

/// The keychain CLI on this machine: macOS `security`, else Linux `secret-tool`.
/// `HLOCK_KEYCHAIN=0` turns the keychain off.
pub fn keychain(ctx: &Ctx) -> Option<(&'static str, PathBuf)> {
    if matches!(ctx.var("HLOCK_KEYCHAIN"), Some("0" | "false" | "off")) {
        return None;
    }
    if cfg!(target_os = "macos") {
        if let Some(p) = ctx.which("security") {
            return Some(("security", p));
        }
    }
    ctx.which("secret-tool").map(|p| ("secret-tool", p))
}

fn keychain_run(bin: &Path, args: &[&str], stdin: Option<&str>, ctx: &Ctx) -> Option<(bool, String)> {
    keychain_run_timeout(bin, args, stdin, ctx, KEYCHAIN_TIMEOUT)
}

fn keychain_run_timeout(bin: &Path, args: &[&str], stdin: Option<&str>, ctx: &Ctx, timeout: Duration) -> Option<(bool, String)> {
    let Some(input) = stdin else {
        let mut cmd = Command::new(bin);
        cmd.args(args).env_clear().envs(&ctx.env).stdin(Stdio::null());
        let out = process::run(cmd, &Limits { timeout: Some(timeout), ..Default::default() }).ok()?;
        return (!out.timed_out).then(|| (out.success, out.stdout_text()));
    };
    let mut child = Command::new(bin)
        .args(args)
        .env_clear()
        .envs(&ctx.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    if let Some(mut pipe) = child.stdin.take() {
        let bytes = input.as_bytes().to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        });
    }
    let stdout_handle = child.stdout.take().map(|so| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = so.take(MAX_VALUE as u64).read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|se| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = se.take(MAX_VALUE as u64).read_to_end(&mut buf);
            buf
        })
    });
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    }?;
    let stdout = stdout_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    let _ = stderr_handle.and_then(|h| h.join().ok());
    Some((status.success(), String::from_utf8_lossy(&stdout).into_owned()))
}

fn check_service(service: &str) -> Result<()> {
    if service.is_empty() || service.chars().any(|c| c == '\0' || c.is_ascii_control()) {
        Err(Error::Manifest(format!("{service:?} isn't a valid keychain service name")))
    } else {
        Ok(())
    }
}

/// A secret from the keychain, if there is one.
pub fn keychain_get(name: &str, ctx: &Ctx) -> Option<String> {
    let (kind, bin) = keychain(ctx)?;
    let name = full_name(name);
    let args: Vec<&str> = match kind {
        "security" => vec!["find-generic-password", "-s", SERVICE, "-a", &name, "-w"],
        _ => vec!["lookup", "service", SERVICE, "account", &name],
    };
    let (ok, out) = keychain_run(&bin, &args, None, ctx)?;
    let v = out.trim_end_matches(['\n', '\r']).to_string();
    (ok && !v.is_empty()).then_some(v)
}

/// Store a secret in the keychain. The value goes over stdin, never on a command line.
pub fn keychain_set(name: &str, value: &str, ctx: &Ctx) -> Result<String> {
    if name.chars().any(|c| c == '\0' || c.is_ascii_control()) {
        return Err(Error::Manifest(format!("{name:?} isn't a valid secret name (control characters aren't allowed)")));
    }
    let name = full_name(name);
    check_name(&name)?;
    check_service(SERVICE)?;
    let (kind, bin) = keychain(ctx).ok_or_else(no_keychain)?;
    if value.is_empty() || value.chars().any(|c| c == '\0' || c.is_ascii_control()) {
        return Err(Error::Manifest("a secret must be one non-empty line without control characters".into()));
    }
    let ok = match kind {
        "security" => {
            // `security -i` reads commands from stdin; quote the value for its parser
            let quoted = value.replace('\\', "\\\\").replace('"', "\\\"");
            // the name is checked to be a plain variable name, but quote it anyway
            let line = format!("add-generic-password -U -s {SERVICE} -a \"{name}\" -l \"hlock {name}\" -w \"{quoted}\"\n");
            keychain_run(&bin, &["-i"], Some(&line), ctx)
        }
        _ => keychain_run(&bin, &["store", "--label", &format!("hlock {name}"), "service", SERVICE, "account", &name], Some(value), ctx),
    };
    match ok {
        Some((true, _)) if keychain_get(&name, ctx).as_deref() == Some(value) => Ok(name),
        _ => Err(Error::Profile(format!("couldn't store {name} with {kind}"))),
    }
}

/// A secret's full name must be a variable name (`HLOCK_SECRET_` and letters, digits,
/// `_`): it goes into an environment, and into the command line `security -i` parses.
pub(crate) fn check_name(name: &str) -> Result<()> {
    let rest = name.strip_prefix(PREFIX).unwrap_or_default();
    if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Ok(())
    } else {
        Err(Error::Manifest(format!("{name:?} isn't a valid secret name (letters, digits and _ only)")))
    }
}

/// Remove a secret from the keychain; false when there was none.
pub fn keychain_delete(name: &str, ctx: &Ctx) -> Result<bool> {
    let (kind, bin) = keychain(ctx).ok_or_else(no_keychain)?;
    let name = full_name(name);
    if keychain_get(&name, ctx).is_none() {
        return Ok(false);
    }
    let args: Vec<&str> = match kind {
        "security" => vec!["delete-generic-password", "-s", SERVICE, "-a", &name],
        _ => vec!["clear", "service", SERVICE, "account", &name],
    };
    keychain_run(&bin, &args, None, ctx);
    Ok(keychain_get(&name, ctx).is_none())
}

fn no_keychain() -> Error {
    Error::Profile(
        "no keychain found (macOS `security`, or Linux `secret-tool` from libsecret); \
         export the variable, or reference it in ~/.config/hlock/secrets.toml"
            .into(),
    )
}

// --------------------------------------------------------------------------- //
// Environment references
// --------------------------------------------------------------------------- //

/// A harness's own reference to an environment variable, from a profile template
/// like `${{name}}` (Claude Code) or `{env:{name}}` (OpenCode).
pub fn env_ref(template: &str, var: &str) -> String {
    template.replace("{name}", var)
}

/// Restrict a file to its owner (it holds a secret value).
pub fn restrict(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(env: &[(&str, &str)], home: &Path) -> Ctx {
        Ctx { home: home.into(), cwd: home.into(), env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).chain([("HLOCK_KEYCHAIN".into(), "0".into())]).collect(), path: vec![] }
    }

    #[test]
    fn names() {
        assert_eq!(full_name("GH_TOKEN"), "HLOCK_SECRET_GH_TOKEN");
        assert_eq!(full_name("HLOCK_SECRET_GH_TOKEN"), "HLOCK_SECRET_GH_TOKEN");
        assert_eq!(full_name("${HLOCK_SECRET_GH_TOKEN}"), "HLOCK_SECRET_GH_TOKEN");
        assert_eq!(env_ref("${{name}}", "HLOCK_SECRET_X"), "${HLOCK_SECRET_X}");
        assert_eq!(env_ref("{env:{name}}", "HLOCK_SECRET_X"), "{env:HLOCK_SECRET_X}");
    }

    #[test]
    fn sources_in_order() {
        let dir = std::env::temp_dir().join(format!("hlock-secrets-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".config/hlock")).unwrap();
        std::fs::write(dir.join("tok"), "from-file\n").unwrap();
        std::fs::write(
            dir.join(".config/hlock/secrets.toml"),
            "[secrets]\nA = { command = \"printf from-command\" }\nHLOCK_SECRET_B = { env = \"OTHER\" }\nC = { file = \"~/tok\" }\nD = { command = \"false\" }\n",
        )
        .unwrap();
        let c = ctx(&[("OTHER", "from-other"), ("HLOCK_SECRET_E", "from-env")], &dir);
        let got = |n: &str| lookup(n, &c).map(|f| (f.value, f.source));
        assert_eq!(got("A"), Some(("from-command".into(), "secrets file (command)".into())));
        assert_eq!(got("B"), Some(("from-other".into(), "secrets file (env)".into())));
        assert_eq!(got("HLOCK_SECRET_C"), Some(("from-file".into(), "secrets file (file)".into())));
        assert_eq!(got("D"), None);
        assert_eq!(got("E"), Some(("from-env".into(), "environment".into())));
        assert_eq!(got("F"), None);
        // literal values don't belong in the file
        std::fs::write(dir.join(".config/hlock/secrets.toml"), "[secrets]\nA = \"sk-literal\"\n").unwrap();
        assert!(references(&c).unwrap_err().to_string().contains("hlock secret set A"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_command_printing_more_than_a_pipe_holds_does_not_hang() {
        let dir = std::env::temp_dir().join(format!("hlock-secrets-big-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = ctx(&[], &dir);
        let t = std::time::Instant::now();
        // 200 KB on stdout (more than a pipe buffer) used to deadlock the polling loop
        let v = run_command("head -c 200000 /dev/zero | tr '\\0' x", &c).unwrap();
        assert_eq!(v.len(), 200_000);
        assert!(t.elapsed() < Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keychain_names_are_plain() {
        let c = ctx(&[], Path::new("/nonexistent"));
        for bad in ["X\" -w evil", "A B", "A;B", "", "GH_TOKEN\0", "GH_TOKEN\n", "GH\x07TOKEN"] {
            assert!(keychain_set(bad, "v", &c).unwrap_err().to_string().contains("isn't a valid secret name"), "{bad:?}");
        }
        assert!(check_name("HLOCK_SECRET_GH_TOKEN").is_ok());
        assert!(check_service("hlock").is_ok());
        assert!(check_service("bad\0svc").is_err());
        assert!(check_service("bad\nsvc").is_err());
        // a fine name gets as far as finding no keychain (HLOCK_KEYCHAIN=0 here)
        assert!(keychain_set("GH_TOKEN", "v", &c).unwrap_err().to_string().contains("no keychain"));
    }

    #[test]
    fn found_debug_redacts_value() {
        let f = Found { value: "sk-super-secret".into(), source: "environment".into() };
        let dbg = format!("{f:?}");
        assert!(!dbg.contains("sk-super-secret"), "{dbg}");
        assert!(dbg.contains("[REDACTED]"), "{dbg}");
        assert!(dbg.contains("environment"), "{dbg}");
    }

    #[cfg(unix)]
    #[test]
    fn command_cache_keys_by_cmd_cwd_and_env() {
        let d1 = std::env::temp_dir().join(format!("hlock-secrets-cache1-{}", std::process::id()));
        let d2 = std::env::temp_dir().join(format!("hlock-secrets-cache2-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d1);
        let _ = std::fs::create_dir_all(&d2);
        let c1 = Ctx { home: d1.clone(), cwd: d1.clone(), env: [("VAL".into(), "one".into()), ("HLOCK_KEYCHAIN".into(), "0".into())].into(), path: vec![] };
        let c2 = Ctx { home: d1.clone(), cwd: d1.clone(), env: [("VAL".into(), "two".into()), ("HLOCK_KEYCHAIN".into(), "0".into())].into(), path: vec![] };
        let c3 = Ctx { home: d2.clone(), cwd: d2.clone(), env: [("VAL".into(), "one".into()), ("HLOCK_KEYCHAIN".into(), "0".into())].into(), path: vec![] };
        let cmd = "printf '%s|%s' \"$PWD\" \"$VAL\"";
        let v1 = run_command(cmd, &c1).unwrap();
        let v2 = run_command(cmd, &c2).unwrap();
        let v3 = run_command(cmd, &c3).unwrap();
        assert_ne!(v1, v2);
        assert_ne!(v1, v3);
        let _ = std::fs::remove_dir_all(&d1);
        let _ = std::fs::remove_dir_all(&d2);
    }

    #[cfg(unix)]
    #[test]
    fn reference_file_rejects_symlinks_and_oversized_files() {
        let d = std::env::temp_dir().join(format!("hlock-secrets-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("real"), "my-secret\n").unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
        std::fs::write(d.join("huge"), vec![b'a'; MAX_VALUE + 16]).unwrap();
        let c = ctx(&[], &d);
        assert_eq!(resolve_reference(&Reference::File(d.join("real").to_string_lossy().into_owned()), &c).as_deref(), Some("my-secret"));
        assert_eq!(resolve_reference(&Reference::File(d.join("link").to_string_lossy().into_owned()), &c), None);
        assert_eq!(resolve_reference(&Reference::File(d.join("huge").to_string_lossy().into_owned()), &c), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn references_propagates_read_errors_other_than_not_found() {
        let d = std::env::temp_dir().join(format!("hlock-secrets-direrr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        // point HLOCK_SECRETS_FILE at a directory so read_to_string fails with a non-NotFound error
        std::fs::create_dir_all(d.join("as-dir")).unwrap();
        let c = ctx(&[("HLOCK_SECRETS_FILE", d.join("as-dir").to_str().unwrap())], &d);
        assert!(references(&c).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn keychain_run_enforces_timeout() {
        let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let c = ctx(&[("PATH", &path)], Path::new("/tmp"));
        let t = std::time::Instant::now();
        let res = keychain_run_timeout(Path::new("/bin/sh"), &["-c", "sleep 30"], None, &c, Duration::from_millis(150));
        assert!(res.is_none());
        assert!(t.elapsed() < Duration::from_secs(5));
        let t2 = std::time::Instant::now();
        let res2 = keychain_run_timeout(Path::new("/bin/sh"), &["-c", "sleep 30"], Some("pw\n"), &c, Duration::from_millis(150));
        assert!(res2.is_none());
        assert!(t2.elapsed() < Duration::from_secs(5));
    }
}
