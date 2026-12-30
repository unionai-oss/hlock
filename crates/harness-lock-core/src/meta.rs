//! `hlock meta`: the locked agent hlock uses for its own judgment work
//! (`specs/meta-harness.md`).
//!
//! The meta harness is pinned in `harness.meta.lock` (an ordinary pinned lock), and
//! optionally configured in `harness.meta.toml`. A *job* is a prompt rendered from
//! project state ([`render`]) plus a check hlock runs itself afterwards
//! ([`verify`]). [`prepare`] builds the command that runs a job in the meta harness,
//! isolated the same way `hlock launch` is.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::capture::{read_config, render_config, PinOutcome};
use crate::error::{Error, Result};
use crate::launch::{self, LaunchOptions};
use crate::localize::{choose_local, subst_value, LocalChoice};
use crate::lockfile::Lockfile;
use crate::manifest::Manifest;
use crate::profiles::{probe_harness, probe_runtime, Ctx, HarnessProfile, LocalProvider, Registry};
use crate::sync::{self, set_pointer, SyncOptions};
use crate::tasks::{EvalPack, PackFile, PLACEHOLDER};

/// The meta harness's optional manifest.
pub const META_MANIFEST_PATH: &str = "harness.meta.toml";
/// The pinned meta harness.
pub const META_LOCK_PATH: &str = "harness.meta.lock";
/// Where run records go, relative to the project.
pub const RUNS_DIR: &str = ".hlock/meta/runs";
/// Set in the meta harness's environment: the variables isolation changed, as a JSON
/// object of original values (`null` for unset). hlock processes put them back.
pub const RESTORE_ENV: &str = "HLOCK_META_RESTORE";

/// Stands in for the prompt while the command is built, before the prompt is rendered.
const PROMPT_TOKEN: &str = "\u{1}hlock-meta-prompt\u{1}";

/// The agent that ships inside hlock (see [`crate::agent`]): the default meta harness.
pub const BUILTIN: &str = "builtin";
/// Harnesses the meta harness can be, most preferred first: the built-in agent, then
/// open-source harnesses the user installs.
pub const META_HARNESSES: &[&str] = &[BUILTIN, "pi", "codex", "goose", "opencode", "hermes"];
/// The model `hlock meta init` picks for each API provider.
pub const DEFAULT_MODELS: &[(&str, &str)] = &[("anthropic", "claude-sonnet-5-5"), ("openai", "gpt-5.5"), ("google", "gemini-3.5-flash")];

/// Built-in jobs: name and description.
pub const BUILTIN_JOBS: [(&str, &str); 4] = [
    ("install", "Install what the project's lock still needs on this machine"),
    ("bootstrap-evals", "Fill in an eval pack with real tasks from this project"),
    ("update", "Update the lock's skills, MCP servers and plugins"),
    ("environment", "Declare in harness.toml the packages the lock's programs need"),
];

// --------------------------------------------------------------------------- //
// harness.meta.toml
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct JobSpec {
    pub description: Option<String>,
    /// The prompt of a custom job; `{lock}`, `{manifest}`, `{project}` and `{meta_lock}` are substituted.
    pub prompt: Option<String>,
    /// A shell command run in the project after the agent exits; exit 0 means verified.
    pub verify: Option<String>,
    /// Text appended to the job's prompt (built-in or custom).
    pub instructions: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RunDefaults {
    /// `interactive` (default) or `headless`.
    pub mode: Option<String>,
}

/// `[model]`: what the meta harness talks to. An API provider (`provider`, with its key
/// in the `key-env` variable), or a local runtime (`runtime`) serving open weights.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default, rename_all = "kebab-case")]
pub struct MetaModel {
    pub provider: Option<String>,
    pub name: Option<String>,
    pub key_env: Option<String>,
    pub runtime: Option<String>,
    pub base_url: Option<String>,
}

impl MetaModel {
    pub fn is_local(&self) -> bool {
        self.runtime.is_some()
    }
}

/// `[agent]`: what the built-in agent may do.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default, rename_all = "kebab-case")]
pub struct AgentSpec {
    /// Command prefixes that run without asking (default: `hlock` and read-only git).
    pub allow: Option<Vec<String>>,
    pub max_steps: Option<u32>,
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct MetaManifest {
    pub target: BTreeMap<String, Value>,
    pub model: MetaModel,
    pub agent: AgentSpec,
    pub run: RunDefaults,
    pub jobs: BTreeMap<String, JobSpec>,
    /// `[deciders.default]`: the decision model the meta harness's checks ask.
    pub deciders: BTreeMap<String, Value>,
}

impl MetaManifest {
    /// `[deciders.default]`, when it names a model.
    pub fn default_decider(&self) -> Result<Option<crate::decide::DeciderConfig>> {
        let Some(v) = self.deciders.get("default") else { return Ok(None) };
        let spec: crate::decide::DeciderSpec = serde_json::from_value(v.clone()).map_err(|e| Error::Manifest(format!("{META_MANIFEST_PATH}: [deciders.default]: {e}")))?;
        let spec = spec.validated("default").map_err(|e| Error::Manifest(format!("{META_MANIFEST_PATH}: {e}")))?;
        Ok(spec.model.clone().map(|m| spec.config(&m)))
    }

    pub fn load(path: &Path) -> Result<MetaManifest> {
        let text = std::fs::read_to_string(path).map_err(|e| Error::Manifest(format!("cannot read {}: {e}", path.display())))?;
        MetaManifest::from_str(&text)
    }

    pub fn from_str(text: &str) -> Result<MetaManifest> {
        let m: MetaManifest = toml::from_str(text).map_err(|e| Error::Manifest(format!("invalid {META_MANIFEST_PATH}: {e}")))?;
        if let Some(mode) = &m.run.mode {
            if !matches!(mode.as_str(), "interactive" | "headless") {
                return Err(Error::Manifest(format!("{META_MANIFEST_PATH}: [run] mode must be \"interactive\" or \"headless\", not {mode:?}")));
            }
        }
        if m.model.name.is_some() && m.model.provider.is_none() && m.model.runtime.is_none() {
            return Err(Error::Manifest(format!("{META_MANIFEST_PATH}: [model] needs a `provider` (an API provider) or a `runtime` (a local one)")));
        }
        if let Some(other) = m.deciders.keys().find(|k| *k != "default") {
            return Err(Error::Manifest(format!("{META_MANIFEST_PATH}: [deciders.{other}] isn't used here; the meta harness takes [deciders.default]")));
        }
        m.default_decider()?;
        for (name, spec) in &m.jobs {
            let builtin = BUILTIN_JOBS.iter().any(|(b, _)| b == name);
            if builtin && (spec.prompt.is_some() || spec.verify.is_some()) {
                return Err(Error::Manifest(format!(
                    "{META_MANIFEST_PATH}: [jobs.{name}] is a built-in job; it takes `instructions` only, not `prompt` or `verify`"
                )));
            }
            if !builtin && spec.prompt.as_deref().map_or(true, |p| p.trim().is_empty()) {
                return Err(Error::Manifest(format!("{META_MANIFEST_PATH}: [jobs.{name}] needs a `prompt`")));
            }
        }
        Ok(m)
    }

    /// `[target] harness`: the meta harness.
    pub fn target_harness(&self) -> Option<String> {
        self.target.get("harness").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
    }

    pub fn headless(&self) -> bool {
        self.run.mode.as_deref() == Some("headless")
    }
}

// --------------------------------------------------------------------------- //
// Choosing and configuring the meta harness
// --------------------------------------------------------------------------- //

/// Whether `name` names the built-in agent.
pub fn is_builtin(name: &str) -> bool {
    matches!(name, BUILTIN | "hlock" | "hlock-agent")
}

/// A profile standing in for the built-in agent, so choosing a model works the same way.
pub fn builtin_profile() -> HarnessProfile {
    HarnessProfile {
        id: BUILTIN.into(),
        name: "built-in agent".into(),
        kind: "builtin".into(),
        open_source: Some(true),
        local_models: Some(true),
        api_keys: crate::agent::PROVIDERS.iter().map(|(p, _, k)| crate::profiles::ApiKey { provider: p.to_string(), env: k.to_string() }).collect(),
        origin: "builtin".into(),
        ..Default::default()
    }
}

/// Why a harness can't be the meta harness (`None` when it can).
pub fn ineligible(p: &HarnessProfile) -> Option<String> {
    if p.kind == "custom" || p.kind == "builtin" {
        return None;
    }
    if p.is_app() {
        return Some(format!("{} is a desktop app; the meta harness must be an agent hlock can start: one of {}", p.name, META_HARNESSES.join(", ")));
    }
    if p.kind != "cli" {
        return Some(format!("{} is a framework; declare a project harness built on it under [harnesses.<id>] in harness.toml", p.name));
    }
    if p.open_source != Some(true) {
        return Some(format!("{} isn't open source; the meta harness must be one of: {}", p.name, META_HARNESSES.join(", ")));
    }
    if p.config_root.env.is_none() {
        return Some(format!("{}'s config root can't be relocated, so it can't have a config of its own", p.name));
    }
    if p.launch.prompt.is_empty() && p.launch.interactive.is_empty() {
        return Some(format!("the {} profile doesn't say how to give it a prompt ([launch] prompt or interactive)", p.name));
    }
    None
}

/// The meta harness's profile: the built-in agent's, or an eligible registry profile.
fn meta_profile<'a>(reg: &'a Registry, name: &str, builtin: &'a HarnessProfile) -> Result<&'a HarnessProfile> {
    if is_builtin(name) {
        Ok(builtin)
    } else {
        eligible_harness(reg, name)
    }
}

fn eligible_harness<'a>(reg: &'a Registry, name: &str) -> Result<&'a HarnessProfile> {
    let p = reg.require_harness(name)?;
    match ineligible(p) {
        Some(why) => Err(Error::Profile(why)),
        None => Ok(p),
    }
}

/// What `hlock meta init` asks for; everything is optional.
#[derive(Debug, Clone, Default)]
pub struct InitOptions {
    pub harness: Option<String>,
    /// An API provider (`anthropic`, `openai`, …) or `local`.
    pub provider: Option<String>,
    pub model: Option<String>,
    /// A local runtime (implies `local`).
    pub runtime: Option<String>,
    pub memory_gb: Option<f64>,
    /// Where the model's API lives, overriding the provider's or runtime's default.
    pub base_url: Option<String>,
}

/// The meta harness and model `hlock meta init` settled on, and what's still missing.
#[derive(Debug, Clone, Serialize, Default)]
pub struct Choice {
    pub harness: String,
    pub harness_name: String,
    pub why: String,
    pub installed: bool,
    /// The command that installs the harness, when it isn't installed.
    pub install: Option<String>,
    pub model: MetaModel,
    pub model_why: String,
    /// The API key variable is set (always true for local models).
    pub key_set: bool,
    pub local: Option<LocalChoice>,
}

/// Choose the meta harness and its model from the options, the API keys in the
/// environment, and the local runtimes installed.
pub fn choose(reg: &Registry, ctx: &Ctx, opts: &InitOptions) -> Result<Choice> {
    let builtin = builtin_profile();
    let (profile, why) = match &opts.harness {
        Some(h) => (meta_profile(reg, h, &builtin)?, "chosen with --harness".to_string()),
        None => (&builtin, "ships with hlock; nothing to install".to_string()),
    };
    let installed = profile.kind != "cli" || probe_harness(profile, ctx).installed;
    let install = (!installed)
        .then(|| {
            profile.install.iter().find_map(|m| {
                let tool = match m.method.as_str() {
                    "npm" => "npm",
                    "brew" | "brew-cask" => "brew",
                    "uv-tool" => "uv",
                    "pip" => "python3",
                    "script" => "sh",
                    _ => return None,
                };
                ctx.which(tool)?;
                sync::install_command(&m.method, m.package.as_deref(), None, m.command.as_deref()).map(|argv| sync::shell_join(&argv))
            })
        })
        .flatten();
    let key_for = |provider: &str| profile.api_keys.iter().find(|k| k.provider == provider).map(|k| k.env.clone());
    let can_local = matches!(profile.kind.as_str(), "custom" | "builtin") || (profile.local_models == Some(true) && !profile.local_provider.is_empty());
    let want_local = opts.runtime.is_some() || opts.provider.as_deref() == Some("local");
    let local_installed = || crate::localize::DEFAULT_RUNTIMES.iter().filter_map(|r| reg.runtime(r)).any(|r| probe_runtime(r, ctx).installed);
    let api = |provider: &str, why: String| -> Result<(MetaModel, String, bool)> {
        let key = key_for(provider).ok_or_else(|| {
            let known: Vec<&str> = profile.api_keys.iter().map(|k| k.provider.as_str()).collect();
            Error::Profile(format!("{} doesn't support the API provider {provider:?} (it supports: {})", profile.name, if known.is_empty() { "none".to_string() } else { known.join(", ") }))
        })?;
        let name = opts.model.clone().or_else(|| DEFAULT_MODELS.iter().find(|(p, _)| *p == provider).map(|(_, m)| m.to_string())).ok_or_else(|| {
            Error::Profile(format!("there's no default {provider} model; pass --model"))
        })?;
        let set = ctx.var(&key).is_some();
        Ok((MetaModel { provider: Some(provider.into()), name: Some(name), key_env: Some(key), ..Default::default() }, why, set))
    };
    let (model, model_why, key_set, local) = if want_local || (opts.provider.is_none() && !profile.api_keys.iter().any(|k| ctx.var(&k.env).is_some()) && can_local && local_installed()) {
        if !can_local {
            return Err(Error::Profile(format!("{} can't use a local model endpoint", profile.name)));
        }
        let lc = choose_local(reg, ctx, opts.runtime.as_deref(), opts.model.as_deref(), opts.memory_gb)?;
        let why = if want_local { "chosen with --local".to_string() } else { format!("no API key is set and {} is installed", lc.runtime_name) };
        let m = MetaModel { runtime: Some(lc.runtime.clone()), name: Some(lc.model.clone()), ..Default::default() };
        (m, why, true, Some(lc))
    } else if let Some(p) = &opts.provider {
        let (m, w, k) = api(p, "chosen with --provider".into())?;
        (m, w, k, None)
    } else if let Some(k) = profile.api_keys.iter().find(|k| ctx.var(&k.env).is_some()) {
        let (m, w, set) = api(&k.provider, format!("{} is set", k.env))?;
        (m, w, set, None)
    } else if let Some(k) = profile.api_keys.first() {
        let (m, w, set) = api(&k.provider, format!("no API key or local runtime found; {} is {}'s first provider", k.provider, profile.name))?;
        (m, w, set, None)
    } else if can_local {
        let lc = choose_local(reg, ctx, None, opts.model.as_deref(), opts.memory_gb)?;
        let m = MetaModel { runtime: Some(lc.runtime.clone()), name: Some(lc.model.clone()), ..Default::default() };
        (m, format!("{} only talks to local models", profile.name), true, Some(lc))
    } else {
        (MetaModel::default(), format!("{} uses its own model settings", profile.name), true, None)
    };
    let mut model = model;
    if opts.base_url.is_some() {
        model.base_url = opts.base_url.clone();
    }
    Ok(Choice { harness: profile.id.clone(), harness_name: profile.name.clone(), why, installed, install, model, model_why, key_set, local })
}

/// A starter `harness.meta.toml` for a choice.
pub fn manifest_text(c: &Choice) -> String {
    // `key = value` lines with their comments lined up
    let line = |kv: String, comment: &str| if comment.is_empty() { format!("{kv}\n") } else { format!("{kv:<30}# {comment}\n") };
    let q = |s: &str| toml::Value::String(s.to_string()).to_string();
    let mut s = String::from("# hlock meta manifest: the agent hlock uses for its own work (hlock meta --help).\n");
    s.push_str("[target]\n");
    s.push_str(&line(format!("harness = {}", q(&c.harness)), &format!("builtin (ships with hlock), or one you install: {}", META_HARNESSES[1..].join(", "))));
    let m = &c.model;
    if m.name.is_some() || m.runtime.is_some() {
        s.push_str("\n[model]\n");
        if let Some(r) = &m.runtime {
            s.push_str(&line(format!("runtime = {}", q(r)), "a local runtime serving open weights (hlock runtime list)"));
        }
        if let Some(p) = &m.provider {
            s.push_str(&line(format!("provider = {}", q(p)), ""));
        }
        if let Some(n) = &m.name {
            s.push_str(&line(format!("name = {}", q(n)), ""));
        }
        if let Some(k) = &m.key_env {
            s.push_str(&line(format!("key-env = {}", q(k)), "the variable holding the API key; the key is never written"));
        }
        if let Some(u) = &m.base_url {
            s.push_str(&line(format!("base-url = {}", q(u)), ""));
        }
    }
    if is_builtin(&c.harness) {
        s.push_str("\n[agent]\n# commands that run without asking; others need your OK, and unattended runs refuse them\n");
        s.push_str(&line(format!("allow = [{}]", crate::agent::DEFAULT_ALLOW.iter().map(|a| q(a)).collect::<Vec<_>>().join(", ")), ""));
    }
    s.push_str("\n[run]\n");
    s.push_str(&line("mode = \"interactive\"".into(), "or \"headless\""));
    s.push_str("\n# Extra instructions for a built-in job, or a custom job:\n# [jobs.install]\n# instructions = \"Prefer Homebrew. Never use sudo.\"\n");
    s
}

/// The meta harness's own environment: a context whose config root is its dedicated
/// directory (the isolated root `hlock launch` uses for the meta lock), the variables
/// that point there, and the root.
pub fn meta_env(profile: &HarnessProfile, ctx: &Ctx, meta_lock_path: &Path) -> (Ctx, BTreeMap<String, String>, PathBuf) {
    let sopts = SyncOptions { prefix: Some(launch::env_prefix(meta_lock_path, ctx)), ..Default::default() };
    let (t, _, iso) = sync::target_ctx(profile, ctx, &sopts);
    let root = profile.config_root(&t);
    (t, iso, root)
}

/// Write `[model]` into the meta harness's own config (never the user's).
pub fn configure(profile: &HarnessProfile, model: &MetaModel, tctx: &Ctx) -> Result<Vec<PathBuf>> {
    if profile.kind != "cli" || (model.name.is_none() && model.runtime.is_none()) {
        return Ok(Vec::new());
    }
    let name = model.name.clone().unwrap_or_default();
    let (templates, vars): (&[LocalProvider], Vec<(&str, String)>) = if let Some(rt) = &model.runtime {
        let base = model.base_url.clone().unwrap_or_else(|| "http://localhost:11434/v1".into());
        let host = base.trim_end_matches('/').trim_end_matches("/v1").to_string();
        (&profile.local_provider, vec![("provider", rt.clone()), ("model", name), ("base_url", base), ("host", host)])
    } else {
        (&profile.api_provider, vec![("provider", model.provider.clone().unwrap_or_default()), ("model", name)])
    };
    if !templates.iter().any(|lp| lp.applies_to(model.runtime.as_deref())) {
        return Err(Error::Profile(format!(
            "the {} profile doesn't say how to set {} model; configure it in `hlock meta launch`, then run `hlock meta pin`",
            profile.name,
            if model.is_local() { "a local" } else { "an API" }
        )));
    }
    let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut per_file: BTreeMap<String, Vec<(String, Value)>> = BTreeMap::new();
    for lp in templates.iter().filter(|lp| lp.applies_to(model.runtime.as_deref())) {
        for (ptr, v) in &lp.set {
            let ptr = subst_value(&Value::String(ptr.clone()), &vars).as_str().unwrap_or_default().to_string();
            per_file.entry(lp.file.clone()).or_default().push((ptr, subst_value(v, &vars)));
        }
    }
    let mut written = Vec::new();
    for (file, sets) in per_file {
        let spec = profile.files.get(&file).ok_or_else(|| Error::Profile(format!("the {} profile has no file {file:?}", profile.id)))?;
        let path = profile.file_path(&file, tctx).ok_or_else(|| Error::Profile(format!("the {} profile has no file {file:?}", profile.id)))?;
        let mut body = read_config(&path, &spec.format)?.unwrap_or_else(|| Value::Object(Default::default()));
        for (ptr, v) in sets {
            set_pointer(&mut body, &ptr, v);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, render_config(&body, &spec.format).map_err(Error::Profile)?)?;
        written.push(path);
    }
    Ok(written)
}

/// The base URL `[model]` points at for a local runtime.
fn local_base_url(reg: &Registry, model: &MetaModel) -> Option<String> {
    let rt = reg.runtime(model.runtime.as_deref()?)?;
    Some(model.base_url.clone().unwrap_or_else(|| format!("http://localhost:{}/v1", rt.ports.first().copied().unwrap_or(8080))))
}

/// `hlock meta pin`: write `[model]` into the meta harness's own config, then pin that
/// config into `out`.
pub fn pin(reg: &Registry, ctx: &Ctx, meta: &MetaManifest, out: &Path, project: Option<&str>, vendor: bool, force: bool) -> Result<PinOutcome> {
    let harness = meta.target_harness().ok_or_else(|| Error::Manifest(format!("{META_MANIFEST_PATH} has no [target] harness; run `hlock meta init`")))?;
    if is_builtin(&harness) {
        return pin_builtin(reg, meta, out, project);
    }
    let profile = eligible_harness(reg, &harness)?;
    let (tctx, _, root) = meta_env(profile, ctx, out);
    sync::ignore_env(&sync::env_dir(profile, &launch::env_prefix(out, ctx), ctx))?;
    std::fs::create_dir_all(&root)?;
    let mut model = meta.model.clone();
    if model.is_local() {
        model.base_url = local_base_url(reg, &model);
    }
    configure(profile, &model, &tctx)?;
    // the meta harness lives in its own config root, which is user scope by construction
    crate::capture::pin(reg, &tctx, Some(&profile.id), None, project, out, vendor, force, crate::capture::UserScope::All)
}

/// The lock for the built-in agent: hlock's version, the model, and what it may do.
fn builtin_lock(reg: &Registry, meta: &MetaManifest, project: Option<&str>) -> Result<Lockfile> {
    let m = &meta.model;
    let model = m.name.clone().ok_or_else(|| Error::Manifest(format!("{META_MANIFEST_PATH}: the built-in agent needs a [model] name")))?;
    let mut llm = crate::lockfile::LLM { role: "default".into(), model, resolved_from: Some(format!("{META_MANIFEST_PATH}#/model")), ..Default::default() };
    if let Some(rt) = &m.runtime {
        llm.provider = rt.clone();
        llm.runtime = Some(rt.clone());
        llm.endpoint = Some(local_base_url(reg, m).ok_or_else(|| Error::Profile(format!("unknown runtime {rt:?} (see hlock runtime list)")))?);
    } else {
        let provider = m.provider.clone().ok_or_else(|| Error::Manifest(format!("{META_MANIFEST_PATH}: [model] needs a provider or a runtime")))?;
        if m.base_url.is_none() && crate::agent::provider_base_url(&provider).is_none() {
            return Err(Error::Manifest(format!(
                "the built-in agent doesn't know where {provider:?} is; set [model] base-url to its OpenAI-compatible endpoint"
            )));
        }
        llm.endpoint = m.base_url.clone();
        if let Some(k) = m.key_env.clone().or_else(|| crate::agent::provider_key_env(&provider).map(str::to_string)) {
            llm.params.insert("key-env".into(), Value::String(k));
        }
        llm.provider = provider;
    }
    let version = env!("CARGO_PKG_VERSION").to_string();
    let mut lf = Lockfile { kind: Some("pin".into()), llm: vec![llm], ..Default::default() };
    lf.stack.insert("name".into(), Value::String(project.unwrap_or(BUILTIN).to_string()));
    lf.stack.insert("harness".into(), Value::String(BUILTIN.into()));
    lf.stack.insert("selection".into(), Value::String("pin".into()));
    lf.harness = crate::lockfile::Harness { name: BUILTIN.into(), version: Some(version.clone()), source: Some(format!("hlock@{version}")), ..Default::default() };
    lf.policy.tool_allowlist = meta.agent.allow.clone().unwrap_or_else(|| crate::agent::DEFAULT_ALLOW.iter().map(|s| s.to_string()).collect());
    lf.policy.max_steps = meta.agent.max_steps.unwrap_or(crate::agent::DEFAULT_MAX_STEPS);
    lf.policy.tool_timeout_seconds = Some(meta.agent.timeout_seconds.unwrap_or(crate::agent::DEFAULT_TIMEOUT_SECONDS));
    lf.provenance.backend = "pin".into();
    Ok(lf)
}

fn pin_builtin(reg: &Registry, meta: &MetaManifest, out: &Path, project: Option<&str>) -> Result<PinOutcome> {
    let lock = builtin_lock(reg, meta, project)?;
    let previous = Lockfile::load(out).ok().filter(Lockfile::is_pin);
    let mut diff = previous.as_ref().map(|p| crate::capture::diff_locks(p, &lock)).unwrap_or_default();
    if let Some(p) = &previous {
        diff.extend(policy_diff(&p.policy, &lock.policy));
    }
    lock.save(out)?;
    Ok(PinOutcome {
        lock,
        path: out.to_path_buf(),
        selection: crate::profiles::Selection { id: BUILTIN.into(), reason: "ships with hlock".into() },
        diff,
        previous: previous.is_some(),
        vendored: Vec::new(),
        warnings: Vec::new(),
        skipped: Default::default(),
    })
}

/// What the built-in agent may do, as drift lines.
fn policy_diff(old: &crate::lockfile::Policy, new: &crate::lockfile::Policy) -> Vec<String> {
    let mut out = Vec::new();
    if old.tool_allowlist != new.tool_allowlist {
        out.push(format!("~ agent allow: {} → {}", old.tool_allowlist.join(", "), new.tool_allowlist.join(", ")));
    }
    if old.max_steps != new.max_steps {
        out.push(format!("~ agent max-steps: {} → {}", old.max_steps, new.max_steps));
    }
    if old.tool_timeout_seconds != new.tool_timeout_seconds {
        out.push(format!("~ agent timeout-seconds: {:?} → {:?}", old.tool_timeout_seconds, new.tool_timeout_seconds));
    }
    out
}

/// `hlock meta check`: what drifted between `harness.meta.toml`, the meta lock, and the
/// meta harness's own config. Empty when everything matches.
pub fn check(reg: &Registry, ctx: &Ctx, meta: Option<&MetaManifest>, lock: &Lockfile, lock_path: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    if is_builtin(&lock.harness.name) {
        let want = env!("CARGO_PKG_VERSION");
        if lock.harness.version.as_deref() != Some(want) {
            out.push(format!("~ harness builtin: the lock pins hlock {}, this is hlock {want}", lock.harness.version.as_deref().unwrap_or("?")));
        }
        if let Some(m) = meta {
            if m.target_harness().is_some_and(|t| !is_builtin(&t)) {
                out.push(format!("~ harness: {META_MANIFEST_PATH} targets {}, the lock pins the built-in agent", m.target_harness().unwrap_or_default()));
            } else {
                let fresh = builtin_lock(reg, m, lock.stack.get("name").and_then(Value::as_str))?;
                out.extend(crate::capture::diff_locks(lock, &fresh));
                out.extend(policy_diff(&lock.policy, &fresh.policy));
            }
        }
        return Ok(out);
    }
    let profile = reg.require_harness(&lock.harness.name)?;
    if let Some(why) = ineligible(profile) {
        out.push(format!("! {why}"));
    }
    if let Some(m) = meta {
        if let Some(t) = m.target_harness() {
            if reg.harness(&t).map(|p| p.id.clone()).unwrap_or(t.clone()) != profile.id {
                out.push(format!("~ harness: {META_MANIFEST_PATH} targets {t}, the lock pins {}", profile.id));
            }
        }
        if let Some(want) = &m.model.name {
            let have = lock.llm.iter().find(|l| l.role == "default").or_else(|| lock.llm.first()).map(|l| l.model.clone());
            if have.as_deref() != Some(want.as_str()) {
                out.push(format!("~ model: {META_MANIFEST_PATH} sets {want}, the lock pins {}", have.unwrap_or_else(|| "none".into())));
            }
        }
    }
    let (tctx, _, _) = meta_env(profile, ctx, lock_path);
    out.extend(crate::capture::check_pin(lock, reg, &tctx)?);
    Ok(out)
}

/// Before a run: what would stop the meta harness from reaching its model.
fn preflight(reg: &Registry, ctx: &Ctx, meta: Option<&MetaManifest>, profile: &HarnessProfile, notes: &mut Vec<String>) -> Result<()> {
    let Some(m) = meta.map(|m| &m.model) else { return Ok(()) };
    if let Some(key) = &m.key_env {
        if ctx.var(key).is_none() {
            return Err(Error::Profile(format!(
                "{key} isn't set; {} reads its {} API key from it. Export it and run the job again",
                profile.name,
                m.provider.as_deref().unwrap_or("provider")
            )));
        }
    }
    if let Some(rt) = m.runtime.as_deref().and_then(|r| reg.runtime(r)) {
        if !probe_runtime(rt, ctx).installed {
            return Err(Error::Profile(format!("{} isn't installed, so the meta harness has no model to talk to; run `hlock meta sync --install`", rt.name)));
        }
        if let Some(name) = &m.name {
            if !crate::capture::locate_model(rt, name, ctx).present {
                let pull = rt.pull.as_ref().map(|p| format!(": `{}`", p.replace("{model}", name))).unwrap_or_default();
                notes.push(format!("{name} isn't on disk yet{pull}"));
            }
        }
    }
    Ok(())
}

// --------------------------------------------------------------------------- //
// Jobs
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, Serialize)]
pub struct JobInfo {
    pub name: String,
    pub description: String,
    pub builtin: bool,
    /// Whether hlock can check the result (always for built-ins; custom jobs with `verify`).
    pub verifies: bool,
}

/// The built-in jobs, then the custom ones from `harness.meta.toml`.
pub fn jobs(meta: Option<&MetaManifest>) -> Vec<JobInfo> {
    let mut out: Vec<JobInfo> = BUILTIN_JOBS
        .iter()
        .map(|(n, d)| JobInfo { name: n.to_string(), description: d.to_string(), builtin: true, verifies: true })
        .collect();
    if let Some(m) = meta {
        for (name, spec) in &m.jobs {
            if BUILTIN_JOBS.iter().any(|(b, _)| b == name) {
                continue;
            }
            out.push(JobInfo {
                name: name.clone(),
                description: spec.description.clone().unwrap_or_default(),
                builtin: false,
                verifies: spec.verify.is_some(),
            });
        }
    }
    out
}

fn job_spec<'a>(name: &str, meta: Option<&'a MetaManifest>) -> Result<Option<&'a JobSpec>> {
    let builtin = BUILTIN_JOBS.iter().any(|(b, _)| *b == name);
    let spec = meta.and_then(|m| m.jobs.get(name));
    if !builtin && spec.is_none() {
        let known: Vec<String> = jobs(meta).into_iter().map(|j| j.name).collect();
        return Err(Error::Profile(format!("unknown meta job {name:?}; known jobs: {}", known.join(", "))));
    }
    Ok(spec)
}

/// Everything a job reads from the project.
#[derive(Debug, Clone, Default)]
pub struct JobInput {
    /// The project directory (where the project's lock lives).
    pub project: PathBuf,
    /// The project's lock.
    pub lock_path: PathBuf,
    pub manifest: Option<Manifest>,
    pub manifest_path: Option<PathBuf>,
    pub meta_lock_path: PathBuf,
    /// `bootstrap-evals`: the pack directory (default: the manifest's first eval pack, else `./evals`).
    pub out: Option<PathBuf>,
    /// `bootstrap-evals`: how many tasks to aim for.
    pub count: usize,
    /// `bootstrap-evals`: the Agent Skill that says how to fill in the pack's template, if one was written.
    pub guide: Option<PathBuf>,
    /// The user's extra instructions.
    pub instructions: String,
    /// `install`: the user asked for desktop apps' own config to be written (`--apps`).
    pub apps: bool,
}

impl JobInput {
    /// A path for prompts and messages: relative to the project when it's inside it.
    fn show(&self, p: &Path) -> String {
        p.strip_prefix(&self.project).map(|r| r.to_string_lossy().into_owned()).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| p.to_string_lossy().into_owned())
    }

    /// The `bootstrap-evals` directory.
    pub fn pack_dir(&self) -> PathBuf {
        if let Some(o) = &self.out {
            return if o.is_absolute() { o.clone() } else { self.project.join(o) };
        }
        if let Some(m) = &self.manifest {
            if let Some(first) = m.eval_packs().first() {
                let p = PathBuf::from(first);
                return if p.is_absolute() { p } else { m.root().join(p) };
            }
        }
        self.project.join("evals")
    }

    fn load_lock(&self) -> Result<Lockfile> {
        if !self.lock_path.exists() {
            return Err(Error::Lockfile(format!(
                "cannot read {}: no such file; write one with `hlock pin` or `hlock resolve`",
                self.show(&self.lock_path)
            )));
        }
        Lockfile::load(&self.lock_path)
    }
}

// --------------------------------------------------------------------------- //
// Prompts
// --------------------------------------------------------------------------- //

/// The job's prompt. `env_note` describes the meta harness's isolation (empty when it
/// runs in place).
pub fn render(job: &str, input: &JobInput, meta: Option<&MetaManifest>, reg: &Registry, ctx: &Ctx, env_note: &str) -> Result<String> {
    let spec = job_spec(job, meta)?;
    let (goal, check) = match job {
        "install" => install_goal(input, reg, ctx)?,
        "bootstrap-evals" => pack_goal(input),
        "update" => update_goal(input, reg, ctx)?,
        "environment" => environment_goal(input, reg, ctx)?,
        _ => {
            let spec = spec.expect("custom jobs have a spec");
            let body = substitute(spec.prompt.as_deref().unwrap_or_default(), input);
            let check = spec.verify.is_some().then(|| format!("hlock meta verify {job}"));
            (body.trim_end().to_string(), check)
        }
    };
    let mut s = String::from(
        "You are hlock's meta harness: the agent hlock (harness-lock) calls for work that needs judgment. \
         When you finish, hlock checks the result itself, so do the job rather than describe it.\n\n",
    );
    s.push_str(&format!("Project: {}\n\n## Job: {job}\n\n{goal}\n\n", input.project.display()));
    s.push_str("## Rules\n\n");
    s.push_str("- Stay inside the job. Don't change files or settings it doesn't need.\n");
    s.push_str("- Ask the user before installing system software or downloading large files, and say how big they are.\n");
    s.push_str("- Never print, log, or commit secret values. Ask the user to set secrets in their shell; don't set them yourself.\n");
    if !env_note.is_empty() {
        s.push_str(&format!("- {env_note}\n"));
    }
    if let Some(c) = check {
        s.push_str(&format!("\n## Check your work\n\nRun `{c}` and fix what it reports before you finish.\n"));
    }
    let extra: Vec<&str> = [spec.and_then(|j| j.instructions.as_deref()), Some(input.instructions.as_str())]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    if !extra.is_empty() {
        s.push_str(&format!("\n## Instructions from the user\n\n{}\n", extra.join("\n\n")));
    }
    Ok(s)
}

fn substitute(template: &str, input: &JobInput) -> String {
    substitute_with(template, input, str::to_string)
}

/// [`substitute`], passing each value through `quote` (for a shell command).
fn substitute_with(template: &str, input: &JobInput, quote: impl Fn(&str) -> String) -> String {
    let manifest = input.manifest_path.as_deref().map(|p| input.show(p)).unwrap_or_else(|| crate::MANIFEST_PATH.into());
    template
        .replace("{lock}", &quote(&input.show(&input.lock_path)))
        .replace("{meta_lock}", &quote(&input.show(&input.meta_lock_path)))
        .replace("{manifest}", &quote(&manifest))
        .replace("{project}", &quote(&input.project.to_string_lossy()))
}

/// How long a custom job's `verify` command may run.
const VERIFY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// The most of each solution file `review_tasks` reads.
const MAX_SOLUTION_READ: usize = 64 * 1024;

fn install_goal(input: &JobInput, reg: &Registry, ctx: &Ctx) -> Result<(String, Option<String>)> {
    let lock = input.load_lock()?;
    let plan = sync::plan(&lock, &input.lock_path, reg, ctx, &SyncOptions { apps: input.apps, ..Default::default() })?;
    let lock_name = input.show(&input.lock_path);
    let mut s = format!(
        "Make this machine match `{lock_name}` for {} {}: install what's missing, so `hlock sync` has nothing left that needs a person.\n\n",
        plan.harness_name,
        plan.version.as_deref().unwrap_or("")
    );
    if let Some(p) = &plan.prefix {
        s.push_str(&format!("`hlock sync` restores the config into an isolated root under `{p}`, not the user's own config. "));
        s.push_str(if input.apps { "The user asked for desktop apps' own config to be written too (`--apps`), so that part is expected.\n\n" } else { "Don't change the user's own config unless they ask.\n\n" });
    } else if input.apps && reg.harness(&plan.harness).is_some_and(|p| p.is_app()) {
        s.push_str(&format!("The user asked for {}'s own config to be written (`--apps`).\n\n", plan.harness_name));
    }
    if let Some(app) = reg.harness(&plan.harness).filter(|p| p.is_app()) {
        if plan.steps.iter().any(|st| st.kind == "harness" && st.status != "satisfied") {
            s.push_str(&app_install_guidance(app, ctx));
        }
    }
    let pending: Vec<&sync::Step> = plan.steps.iter().filter(|st| st.status != "satisfied" && !st.optional && st.needs.is_none()).collect();
    let (secrets, steps): (Vec<&sync::Step>, Vec<&sync::Step>) = pending.into_iter().partition(|st| st.kind == "secret");
    if steps.is_empty() {
        s.push_str("Nothing is missing that you can install. ");
    } else {
        s.push_str("Steps still missing, in order:\n\n");
        for (i, st) in steps.iter().enumerate() {
            s.push_str(&format!("{}. **{}**", i + 1, st.title));
            if st.status == "auto" {
                s.push_str(if input.apps { " (`hlock sync --apps --yes` does this)" } else { " (`hlock sync --yes` does this)" });
            }
            s.push('\n');
            if !st.reason.is_empty() {
                s.push_str(&format!("   - Why: {}\n", st.reason));
            }
            if let Some(c) = &st.command {
                s.push_str(&format!("   - Suggested: `{c}`\n"));
            }
            if let Some(v) = &st.verify {
                s.push_str(&format!("   - Check: `{v}`\n"));
            }
        }
        s.push_str("\nThe suggested commands are a starting point: use what works on this machine, and pin the exact versions listed.\n\n");
    }
    if !secrets.is_empty() {
        let names: Vec<String> = secrets.iter().map(|st| st.id.trim_start_matches("secret:").to_string()).collect();
        s.push_str(&format!(
            "These secrets are the user's to set; tell them which ones are missing at the end (they can store each with `hlock secret set NAME`), and don't set them: {}.\n\n",
            names.join(", ")
        ));
    }
    if !plan.apps.is_empty() {
        s.push_str(&format!("Writing {}'s own config is the user's call: don't run `hlock sync --apps` yourself; tell them it's what's left.\n\n", app_names(&plan)));
    }
    let apps_flag = if input.apps { " --apps" } else { "" };
    s.push_str(&format!("Finish by running `hlock sync{apps_flag} --yes`, which performs the remaining automatic steps."));
    Ok((s, Some(format!("hlock meta verify install{apps_flag}"))))
}

/// The names of the desktop apps a plan needs `--apps` for.
fn app_names(plan: &sync::Plan) -> String {
    plan.apps.join(", ")
}

/// What an agent needs to install a desktop app: where hlock looks for it, how it's
/// installed here, and how to check. hlock writes the app's config itself, so the app
/// needn't be opened first.
pub fn app_install_guidance(app: &HarnessProfile, ctx: &Ctx) -> String {
    let mut s = format!("{} is a desktop app, which reads only its own config. To install it:\n\n", app.name);
    let os = ctx.os();
    for m in &app.install {
        match (m.method.as_str(), m.package.as_deref()) {
            ("brew-cask", Some(p)) if os == "macos" => s.push_str(&format!("- With Homebrew: `brew install --cask {p}`\n")),
            ("app", _) => {
                if let Some(c) = &m.command {
                    s.push_str(&format!("- Otherwise: {c}\n"));
                }
            }
            _ => {}
        }
    }
    if let Some(a) = &app.app {
        if os == "macos" && !a.bundles.is_empty() {
            s.push_str(&format!("- hlock looks for {} in /Applications and ~/Applications. Install into ~/Applications when /Applications would need `sudo`, and ask the user before anything that needs admin rights.\n", a.bundles.join(" or ")));
        }
    }
    s.push_str(&format!("- You don't need to open the app: hlock creates its config when it writes it.\n- Check: `hlock harness show {}` reports it installed.\n\n", app.id));
    s
}

fn pack_goal(input: &JobInput) -> (String, Option<String>) {
    let dir = input.pack_dir();
    let shown = input.show(&dir);
    let check = Some(format!("hlock meta verify bootstrap-evals --out {shown}"));
    let name = input.manifest.as_ref().map(Manifest::name).unwrap_or_else(|| {
        input.project.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "agent".into())
    });
    let text = std::fs::read_to_string(dir.join("pack.toml")).unwrap_or_default();
    if text.is_empty() {
        return (
            format!("There's no eval pack in `{shown}` yet. Write one with `hlock evals init {shown} --template <template>` (`hlock evals templates` lists them), then fill it in with real tasks from this project ({name})."),
            check,
        );
    }
    let ids: Vec<String> = toml::from_str::<PackFile>(&text).map(|p| p.task.into_iter().map(|t| t.id).collect()).unwrap_or_default();
    let open_slots = text.contains(PLACEHOLDER)
        || EvalPack::load(&dir.to_string_lossy(), None).is_ok_and(|p| p.tasks.iter().any(|t| t.prompt_text.contains(PLACEHOLDER)));
    let mut s = if open_slots {
        format!(
            "Fill in the eval pack template in `{shown}`: replace every `{PLACEHOLDER}` slot with a real task from this project ({name}), \
             so the tasks look like the work its users actually hand to an agent. Aim for at least {} tasks.\n\n",
            input.count
        )
    } else {
        format!(
            "Add tasks to the eval pack in `{shown}` (it has {}), drawn from real work in this project ({name}), until it has at least {}. \
             Don't remove or rewrite existing tasks, and bump the pack's `version`.\n\n",
            if ids.is_empty() { "no tasks".to_string() } else { ids.join(", ") },
            input.count
        )
    };
    match &input.guide {
        Some(g) => s.push_str(&format!("Follow the guide in `{}`: where to look for tasks, the task kinds, and the rules for writing them.", input.show(g))),
        None => s.push_str("Each task needs a prompt file, the fixtures it needs in `workspace/`, an expected artifact, and graders that check \
             what's in it, not just that it exists: a `tests` script for what a program can check, or a `judge` rubric for writing \
             (see https://docs.hlock.ai/guides/eval-packs/#grading). Put what a correct run leaves in the task's `solution/`. \
             Never copy secrets or personal data into a task."),
    }
    if let Some(t) = input.manifest.as_ref().and_then(Manifest::target_harness) {
        s.push_str(&format!("\n\nThe project's agent runs in {t}."));
    }
    (s, check)
}

/// The manifest the `environment` job edits, read again from disk (the agent changed it).
fn environment_manifest(input: &JobInput) -> Result<(PathBuf, Manifest)> {
    let path = input.manifest_path.clone().unwrap_or_else(|| input.project.join(crate::MANIFEST_PATH));
    if !path.is_file() {
        return Err(Error::Manifest(format!("the environment job declares packages in harness.toml, and {} doesn't exist; write one with `hlock init` or `hlock add`", input.show(&path))));
    }
    Ok((path.clone(), Manifest::load(&path)?))
}

fn environment_goal(input: &JobInput, reg: &Registry, ctx: &Ctx) -> Result<(String, Option<String>)> {
    let (path, m) = environment_manifest(input)?;
    let found = crate::envsuggest::for_lock(&input.lock_path, Some(&m), reg, ctx)?;
    let manifest = input.show(&path);
    let mut s = format!(
        "Declare in `{manifest}`'s `[environment]` what the stack in `{}` needs installed, so a fresh machine or image can be set up from it.\n\n",
        input.show(&input.lock_path)
    );
    if found.is_empty() {
        s.push_str("hlock found no programs the stack runs besides the harness. Look over its skills and instructions for any it calls, and declare those.\n\n");
    } else {
        s.push_str("hlock found these programs the stack runs. `high` ones it runs as written (an MCP server, a hook, a setting); `low` ones are in a script or a code block, and may be only an example:\n\n");
        for c in &found {
            s.push_str(&format!("- {}\n", crate::envsuggest::describe(c)));
        }
        s.push('\n');
    }
    s.push_str(&format!(
        "For each `missing` one:\n\n\
         1. Decide whether the stack needs it: read the scripts and instructions named.\n\
         2. If it does, add its package to `[environment]`: to `apt` (Debian and Ubuntu) and `brew` (macOS) for a system program, or to `pip` or `npm` when that's how it installs everywhere. The package names above are suggestions: check them (`apt-cache show NAME`, `brew info NAME`) when you're unsure, and use the right one.\n\
         3. If it doesn't, add the program's name to `[environment] ignore`.\n\n\
         Edit only `[environment]` in `{manifest}`: leave the rest of the file, and its comments, as they are. Don't install anything. `hlock env suggest` lists the programs again, with what's declared now."
    ));
    Ok((s, Some("hlock meta verify environment".into())))
}

/// The top-level tables of `harness.toml` besides `[environment]` that differ from its
/// committed version, or `None` when git has no committed version to compare.
fn changed_outside_environment(input: &JobInput, path: &Path) -> Option<Vec<String>> {
    let rel = path.strip_prefix(&input.project).ok()?.to_string_lossy().replace('\\', "/");
    let mut c = std::process::Command::new("git");
    c.args(["show", &format!("HEAD:{rel}")]).current_dir(&input.project).stdin(std::process::Stdio::null());
    let out = crate::process::run(c, &crate::process::Limits::timeout(std::time::Duration::from_secs(10))).ok().filter(|o| o.success)?;
    let mut before: toml::Table = out.stdout_text().parse().ok()?;
    let mut now: toml::Table = std::fs::read_to_string(path).ok()?.parse().ok()?;
    before.remove("environment");
    now.remove("environment");
    let keys: std::collections::BTreeSet<&String> = before.keys().chain(now.keys()).collect();
    Some(keys.into_iter().filter(|k| before.get(*k) != now.get(*k)).map(|k| k.to_string()).collect())
}

fn update_goal(input: &JobInput, reg: &Registry, ctx: &Ctx) -> Result<(String, Option<String>)> {
    let lock = input.load_lock()?;
    let lock_name = input.show(&input.lock_path);
    if !lock.is_pin() {
        return Err(Error::Lockfile(format!(
            "{lock_name} is a resolved lock; its components come from harness.toml, so update them there (or plan it with `hlock upgrade`). The update job works on pinned locks."
        )));
    }
    let profile = reg.require_harness(&lock.harness.name)?;
    let mut s = format!(
        "Update the skills, MCP servers and plugins pinned in `{lock_name}` for {} to their newest upstream releases. \
         Apply each update through {}'s own mechanism (its plugin commands, the package version in an MCP server's arguments, a skill's git source), \
         skip anything that looks like a breaking change unless the user says otherwise, and finish with a short summary of what you changed and what you skipped.\n\n",
        profile.name, profile.name
    );
    s.push_str(&format!("{}'s config root on this machine: `{}`\n\n", profile.name, profile.config_root(ctx).display()));
    let mut any = false;
    if !lock.skill.is_empty() {
        any = true;
        s.push_str("Skills:\n");
        for sk in &lock.skill {
            s.push_str(&format!("- {} ({}{})\n", sk.name, sk.origin, sk.source.as_deref().map(|x| format!(", {x}")).unwrap_or_default()));
        }
        s.push('\n');
    }
    if !lock.tool.is_empty() {
        any = true;
        s.push_str("MCP servers:\n");
        for t in &lock.tool {
            let how = match (&t.url, &t.command) {
                (Some(u), _) => u.clone(),
                (None, Some(c)) => std::iter::once(c.clone()).chain(t.args.iter().cloned()).collect::<Vec<_>>().join(" "),
                _ => String::new(),
            };
            s.push_str(&format!("- {} ({}) {how}\n", t.name, t.transport.as_deref().unwrap_or("?")));
        }
        s.push('\n');
    }
    if !lock.native.is_empty() {
        any = true;
        s.push_str("Plugins:\n");
        for n in &lock.native {
            s.push_str(&format!("- {} {} ({}{})\n", n.name, n.version.as_deref().unwrap_or(""), n.kind, n.source.as_deref().map(|x| format!(", {x}")).unwrap_or_default()));
        }
        s.push('\n');
    }
    if !any {
        s.push_str("The lock pins no skills, MCP servers or plugins, so there may be nothing to update.\n\n");
    }
    s.push_str(&format!("Don't edit `{lock_name}`; hlock re-pins it after you finish."));
    Ok((s.trim_end().to_string(), Some("hlock meta verify update".into())))
}

// --------------------------------------------------------------------------- //
// Verification
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, Serialize, Default)]
pub struct Verdict {
    pub job: String,
    /// `verified`, `failed`, `needs-you` (only the user can finish it), or `unverified`.
    pub status: String,
    pub summary: String,
    pub details: Vec<String>,
    /// `install`: the secrets the user still has to set.
    pub secrets: Vec<String>,
    /// `update`: changes since the lock.
    pub diff: Vec<String>,
}

impl Verdict {
    fn new(job: &str, status: &str, summary: impl Into<String>) -> Verdict {
        Verdict { job: job.into(), status: status.into(), summary: summary.into(), ..Default::default() }
    }
}

/// The decision model the meta harness's checks ask: `[deciders.default]` in
/// `harness.meta.toml`, else the project's.
fn meta_decider(meta: Option<&MetaManifest>, input: &JobInput) -> Result<Option<crate::decide::DeciderConfig>> {
    if let Some(d) = meta.map(MetaManifest::default_decider).transpose()?.flatten() {
        return Ok(Some(d));
    }
    Ok(input.manifest.as_ref().and_then(|m| m.deciders().ok()).and_then(|d| d.get("default").and_then(|s| s.model.clone().map(|m| s.config(&m)))))
}

/// Whose move a missing install step is, as a decision model reads it.
fn whose_move(cfg: &crate::decide::DeciderConfig, step: &sync::Step) -> Option<String> {
    let var = |k: &str| std::env::var(k).ok();
    let ep = cfg.endpoint(&var).ok()?;
    let q = crate::decide::Question::choice(
        "whose",
        "This setup step is still missing on this machine. What does it take to finish it?",
        &[
            ("an agent", "a command an agent can run: install a package, start a service"),
            ("the network", "a download or a connection that didn't work"),
            ("permissions", "elevated permissions: sudo, an administrator"),
            ("you", "a person: a login, a secret, a license, or a choice"),
        ],
    );
    let state = json!({"step": step.title, "why": step.reason, "suggested_command": step.command});
    let d = crate::decide::decide(&ep, &state, &[q]).ok()?;
    let a = d.answers.first()?;
    Some(format!("needs {} (P={:.2})", a.value.as_str()?, a.probability()))
}

/// Which changes since a pinned lock a decision model reads as risky to a working setup.
fn risky_changes(cfg: &crate::decide::DeciderConfig, diff: &[String]) -> Vec<String> {
    let var = |k: &str| std::env::var(k).ok();
    let Ok(ep) = cfg.endpoint(&var) else { return vec![] };
    let qs: Vec<crate::decide::Question> = diff
        .iter()
        .enumerate()
        .map(|(i, _)| crate::decide::Question::noul(&format!("c{i}"), "This change to an agent's setup could break something that works: a new major version, a removed or renamed component, or a changed default."))
        .collect();
    let mut out = Vec::new();
    // one question per change, each about its own line
    for (i, line) in diff.iter().enumerate() {
        let Ok(d) = crate::decide::decide(&ep, &json!({"change": line}), std::slice::from_ref(&qs[i])) else { break };
        if let Some(p) = d.answers.first().map(|a| a.probability()).filter(|p| *p >= 0.5) {
            out.push(format!("warning: may break something: {} (P={p:.2})", line.trim()));
        }
    }
    out
}

/// Ask a decision model about each task: does its prompt stand alone, do its graders
/// check what it asks, and does its solution do it. Advisory: warnings, never errors.
fn review_tasks(pack: &EvalPack, cfg: &crate::decide::DeciderConfig) -> Vec<String> {
    use crate::decide::Question;
    let var = |k: &str| std::env::var(k).ok();
    let ep = match cfg.endpoint(&var) {
        Ok(ep) => ep,
        Err(e) => return vec![format!("warning: couldn't review the tasks with {}: {e}", cfg.model)],
    };
    let mut out = Vec::new();
    for t in &pack.tasks {
        let graders: Vec<String> = t.grader_list().into_iter().flatten().map(|g| g.label()).collect();
        let mut solution = serde_json::Map::new();
        if let Some(dir) = t.solution.as_ref().map(|s| pack.path.join(s)).filter(|p| crate::fsutil::within(&pack.path, p) && p.is_dir()) {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten().take(3) {
                // a regular file only (no symlinks out of the pack, no FIFOs), and only its start
                if let Ok(text) = crate::fsutil::read_regular_text(&e.path(), MAX_SOLUTION_READ) {
                    solution.insert(e.file_name().to_string_lossy().into_owned(), json!(text.chars().take(4000).collect::<String>()));
                }
            }
        }
        let state = json!({"prompt": t.prompt_text.trim(), "expected_files": t.expected_artifacts(), "graders": graders, "solution": solution});
        let mut qs = vec![
            ("stands alone", "the prompt may lean on context it doesn't give", Question::noul("alone", "The task's prompt stands on its own: someone with only this prompt and the workspace could do the task, with no earlier conversation.")),
            ("graders", "its graders may not check what the prompt asks for", Question::noul("graders", "The graders check what the prompt asks for, not just that a file exists.")),
        ];
        if !solution.is_empty() {
            qs.push(("solution", "its solution may not do what the prompt asks", Question::noul("solution", "The solution files do what the prompt asks.")));
        }
        let questions: Vec<Question> = qs.iter().map(|(_, _, q)| q.clone()).collect();
        match crate::decide::decide(&ep, &state, &questions) {
            Ok(d) => {
                for (_, warning, q) in &qs {
                    if let Some(p) = d.get(&q.id).map(|a| a.probability()).filter(|p| *p < 0.5) {
                        out.push(format!("warning: {}: {warning} ({} P={p:.2})", t.id, d.model));
                    }
                }
            }
            Err(e) => {
                out.push(format!("warning: couldn't review the tasks with {}: {e}", cfg.model));
                break;
            }
        }
    }
    out
}

/// hlock's own check of a job's result.
pub fn verify(job: &str, input: &JobInput, meta: Option<&MetaManifest>, reg: &Registry, ctx: &Ctx) -> Result<Verdict> {
    let spec = job_spec(job, meta)?;
    match job {
        "install" => {
            let lock = input.load_lock()?;
            let plan = sync::plan(&lock, &input.lock_path, reg, ctx, &SyncOptions { apps: input.apps, ..Default::default() })?;
            let pending: Vec<&sync::Step> = plan.steps.iter().filter(|st| st.status != "satisfied" && !st.optional).collect();
            // steps that write a desktop app's own config wait for the user's --apps, like secrets
            let (apps, pending): (Vec<&sync::Step>, Vec<&sync::Step>) = pending.into_iter().partition(|st| st.needs.is_some());
            let (secrets, steps): (Vec<&sync::Step>, Vec<&sync::Step>) = pending.into_iter().partition(|st| st.kind == "secret");
            let secret_names: Vec<String> = secrets.iter().map(|st| st.id.trim_start_matches("secret:").to_string()).collect();
            let mut v = if !steps.is_empty() {
                let mut v = Verdict::new(job, "failed", format!("{} step{} still missing", steps.len(), if steps.len() == 1 { "" } else { "s" }));
                v.details = steps.iter().map(|st| format!("{}{}", st.title, if st.reason.is_empty() { String::new() } else { format!(" ({})", st.reason) })).collect();
                if let Some(cfg) = meta_decider(meta, input)? {
                    for (line, st) in v.details.iter_mut().zip(&steps) {
                        if let Some(whose) = whose_move(&cfg, st) {
                            line.push_str(&format!(" — {whose}"));
                        }
                    }
                }
                v
            } else if apps.is_empty() && !secrets.is_empty() {
                Verdict::new(job, "needs-you", format!("installed; {} secret{} left for you to set", secrets.len(), if secrets.len() == 1 { "" } else { "s" }))
            } else if !apps.is_empty() {
                let mut left = Vec::new();
                if !apps.is_empty() {
                    left.push(format!("{}'s own config to write with hlock sync --apps", app_names(&plan)));
                }
                if !secrets.is_empty() {
                    left.push(format!("{} secret{} for you to set", secrets.len(), if secrets.len() == 1 { "" } else { "s" }));
                }
                Verdict::new(job, "needs-you", format!("installed; left: {}", left.join(", ")))
            } else {
                Verdict::new(job, "verified", format!("this machine matches {}", input.show(&input.lock_path)))
            };
            v.secrets = secret_names;
            Ok(v)
        }
        "bootstrap-evals" => {
            let dir = input.pack_dir();
            let shown = input.show(&dir);
            let pack = match EvalPack::load(&dir.to_string_lossy(), None) {
                Ok(p) => p,
                Err(e) => {
                    let mut v = Verdict::new(job, "failed", format!("{shown} isn't an eval pack"));
                    v.details.push(e.to_string());
                    return Ok(v);
                }
            };
            let issues = pack.check_with(input.manifest.as_ref().and_then(Manifest::judge).as_ref());
            let line = |i: &crate::tasks::PackIssue| format!("{}{}{}", if i.level == "error" { "" } else { "warning: " }, i.task.as_deref().map(|t| format!("{t}: ")).unwrap_or_default(), i.message);
            let errors: Vec<String> = issues.iter().filter(|i| i.level == "error").map(line).collect();
            let n = pack.tasks.len();
            let mut v = if errors.is_empty() {
                Verdict::new(job, "verified", format!("{n} task{} in {shown}", if n == 1 { "" } else { "s" }))
            } else {
                let mut v = Verdict::new(job, "failed", format!("{shown} isn't ready: {} error{}", errors.len(), if errors.len() == 1 { "" } else { "s" }));
                v.details = errors;
                v
            };
            v.details.extend(issues.iter().filter(|i| i.level != "error").map(line));
            if let Some(cfg) = meta_decider(meta, input)? {
                v.details.extend(review_tasks(&pack, &cfg));
            }
            if input.count > 0 && n < input.count && v.status == "verified" {
                v.details.push(format!("asked for {}, got {n}", input.count));
            }
            Ok(v)
        }
        "update" => {
            let lock = input.load_lock()?;
            if !lock.is_pin() {
                return Err(Error::Lockfile(format!("{} is a resolved lock; the update job works on pinned locks", input.show(&input.lock_path))));
            }
            let diff = crate::capture::check_pin(&lock, reg, ctx)?;
            let mut v = if diff.is_empty() {
                Verdict::new(job, "verified", "no changes: everything matches the lock")
            } else {
                Verdict::new(job, "verified", format!("{} change{} since {}", diff.len(), if diff.len() == 1 { "" } else { "s" }, input.show(&input.lock_path)))
            };
            if let (false, Some(cfg)) = (diff.is_empty(), meta_decider(meta, input)?) {
                v.details.extend(risky_changes(&cfg, &diff));
            }
            v.diff = diff;
            Ok(v)
        }
        "environment" => {
            let (path, m) = match environment_manifest(input) {
                Ok(x) => x,
                Err(e) => {
                    let mut v = Verdict::new(job, "failed", "harness.toml doesn't load");
                    v.details.push(e.to_string());
                    return Ok(v);
                }
            };
            let found = crate::envsuggest::for_lock(&input.lock_path, Some(&m), reg, ctx)?;
            let missing = |conf: &str| found.iter().filter(|c| c.status == "missing" && c.confidence == conf).collect::<Vec<_>>();
            let (high, low) = (missing("high"), missing("low"));
            let declared = found.iter().filter(|c| c.status == "declared").count();
            let ignored = found.iter().filter(|c| c.status == "ignored").count();
            let mut v = if high.is_empty() {
                Verdict::new(job, "verified", format!("{declared} program{} declared, {ignored} ignored", if declared == 1 { "" } else { "s" }))
            } else {
                let mut v = Verdict::new(job, "failed", format!("{} program{} the stack runs {} neither declared nor ignored", high.len(), if high.len() == 1 { "" } else { "s" }, if high.len() == 1 { "is" } else { "are" }));
                v.details = high.iter().map(|c| crate::envsuggest::describe(c)).collect();
                v
            };
            v.details.extend(low.iter().map(|c| format!("warning: maybe needed: {}", crate::envsuggest::describe(c))));
            if let Some(keys) = changed_outside_environment(input, &path).filter(|k| !k.is_empty()) {
                v.details.push(format!("warning: {} changed outside [environment] since the last commit: {}", input.show(&path), keys.join(", ")));
            }
            Ok(v)
        }
        _ => {
            let spec = spec.expect("custom jobs have a spec");
            let Some(raw_cmd) = &spec.verify else {
                return Ok(Verdict::new(job, "unverified", "this job has no `verify` command"));
            };
            // gate the declared verify command template in TrustStore before executing
            if let Some(exe) = crate::trust::backend_executable("meta-verify", job, Some(std::slice::from_ref(raw_cmd)), None) {
                crate::trust::require_approved(&exe, ctx)?;
            }
            // the paths go into a shell command, so they're quoted
            let cmd = substitute_with(raw_cmd, input, crate::fsutil::shell_quote);
            let mut c = if cfg!(windows) {
                let mut c = std::process::Command::new("cmd");
                c.args(["/C", &cmd]);
                c
            } else {
                let mut c = std::process::Command::new("sh");
                c.args(["-c", &cmd]);
                c
            };
            c.current_dir(&input.project).env_clear().envs(&ctx.env).stdin(std::process::Stdio::null());
            let out = crate::process::run(c, &crate::process::Limits::timeout(VERIFY_TIMEOUT))
                .map_err(|e| Error::Profile(format!("cannot run `{cmd}`: {e}")))?;
            let text = out.text();
            let tail: Vec<String> = text.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().map(str::to_string).collect();
            let mut v = if out.success {
                Verdict::new(job, "verified", format!("`{cmd}` passed"))
            } else if out.timed_out {
                Verdict::new(job, "failed", format!("`{cmd}` timed out after {}s", VERIFY_TIMEOUT.as_secs()))
            } else {
                Verdict::new(job, "failed", format!("`{cmd}` exited with {}", out.code.unwrap_or(-1)))
            };
            v.details = tail;
            Ok(v)
        }
    }
}

// --------------------------------------------------------------------------- //
// Running a job
// --------------------------------------------------------------------------- //

/// Shell prefix that undoes isolation for one command: `env -u VAR` or `env VAR=value`.
pub fn restore_prefix(changed: &BTreeMap<String, Option<String>>) -> String {
    let mut parts = vec!["env".to_string()];
    for (k, v) in changed {
        match v {
            Some(v) => parts.push(sync::shell_join(&[format!("{k}={v}")])),
            None => parts.push(format!("-u {k}")),
        }
    }
    parts.join(" ")
}

/// Put back the variables a meta session's isolation changed (see [`RESTORE_ENV`]),
/// so an `hlock` command run by the meta harness acts on the user's real setup.
pub fn restore_env(env: &mut BTreeMap<String, String>) {
    let Some(marker) = env.remove(RESTORE_ENV) else { return };
    let Ok(Value::Object(changed)) = serde_json::from_str::<Value>(&marker) else { return };
    for (k, v) in changed {
        match v.as_str() {
            Some(orig) => {
                env.insert(k, orig.to_string());
            }
            None => {
                env.remove(&k);
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Run non-interactively (default: `harness.meta.toml`'s `[run] mode`, else interactive).
    pub headless: Option<bool>,
    /// Only build the command: what would stop the run becomes a note.
    pub dry_run: bool,
    pub allow_version_mismatch: bool,
}

/// A job ready to run: the command, its environment, and the rendered prompt.
#[derive(Debug, Clone, Serialize, Default)]
pub struct Prepared {
    pub job: String,
    pub harness: String,
    pub harness_name: String,
    pub harness_version: Option<String>,
    /// `interactive` or `headless`.
    pub mode: String,
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub root: Option<PathBuf>,
    pub prompt: String,
    /// True when the harness can't take a first message: the user points it at the prompt file.
    pub paste: bool,
    pub done: Vec<String>,
    pub notes: Vec<String>,
    pub missing_secrets: Vec<String>,
    /// Secret values for the harness's environment (see [`launch::LaunchPrep`]); never printed.
    pub secret_env: BTreeMap<String, String>,
}

/// Build the command that runs `job` in the meta harness pinned in `meta_lock`.
pub fn prepare(job: &str, input: &JobInput, meta: Option<&MetaManifest>, meta_lock: &Lockfile, reg: &Registry, ctx: &Ctx, opts: &RunOptions) -> Result<Prepared> {
    job_spec(job, meta)?;
    let builtin = builtin_profile();
    let profile = meta_profile(reg, &meta_lock.harness.name, &builtin)?;
    if profile.kind == "builtin" {
        return prepare_builtin(job, input, meta, meta_lock, reg, ctx, opts);
    }
    let code = profile.kind != "cli";
    let mut headless = opts.headless.unwrap_or_else(|| meta.is_some_and(MetaManifest::headless));
    let mut notes = Vec::new();
    if let Err(e) = preflight(reg, ctx, meta, profile, &mut notes) {
        if !opts.dry_run {
            return Err(e);
        }
        notes.push(e.to_string().trim_start_matches("profile error: ").to_string());
    }
    if code && !headless {
        notes.push(format!("{} is a code harness, so the job runs headless", profile.name));
        headless = true;
    }
    // headless runs use the profile's `[launch] prompt`; interactive ones its `interactive` arguments
    let (args, prompt, paste) = if code {
        (vec![PROMPT_TOKEN.to_string()], None, false)
    } else if headless {
        if profile.launch.prompt.is_empty() {
            return Err(Error::Profile(format!(
                "{} has no non-interactive mode in its profile ([launch] prompt); run the job interactively",
                profile.name
            )));
        }
        (Vec::new(), Some(PROMPT_TOKEN.to_string()), false)
    } else if profile.launch.interactive.is_empty() {
        (Vec::new(), None, true)
    } else {
        (profile.launch.interactive.iter().map(|a| a.replace("{prompt}", PROMPT_TOKEN)).collect(), None, false)
    };
    let lopts = LaunchOptions {
        allow_version_mismatch: opts.allow_version_mismatch,
        workspace: Some(input.project.clone()),
        prompt,
        ..Default::default()
    };
    let prep = launch::prepare(meta_lock, &input.meta_lock_path, reg, ctx, &lopts, &args)?;
    notes.extend(prep.notes.iter().cloned());

    // what isolation changed, so hlock (and the agent) can undo it for the real setup
    let changed: BTreeMap<String, Option<String>> = if code {
        BTreeMap::new()
    } else {
        prep.env.keys().map(|k| (k.clone(), ctx.env.get(k).cloned())).collect()
    };
    let env_note = if changed.is_empty() {
        String::new()
    } else {
        let vars: Vec<String> = prep.env.iter().map(|(k, v)| format!("{k}={}", input.show(Path::new(v)))).collect();
        format!(
            "Your own configuration is isolated: this session runs with {}, and commands you run inherit it. \
             `hlock` commands put the user's real values back on their own. For any other command that must act on the user's real setup \
             (a harness's own CLI, installing plugins or skills), prefix it with `{}`.",
            vars.join(" "),
            restore_prefix(&changed)
        )
    };
    let prompt = render(job, input, meta, reg, ctx, &env_note)?;
    let fill = |s: &String| s.replace(PROMPT_TOKEN, &prompt);
    let mut env: BTreeMap<String, String> = prep.env.iter().map(|(k, v)| (k.clone(), fill(v))).collect();
    if !changed.is_empty() {
        let marker: serde_json::Map<String, Value> = changed.iter().map(|(k, v)| (k.clone(), v.clone().map(Value::String).unwrap_or(Value::Null))).collect();
        env.insert(RESTORE_ENV.into(), Value::Object(marker).to_string());
    }
    Ok(Prepared {
        job: job.into(),
        harness: profile.id.clone(),
        harness_name: profile.name.clone(),
        harness_version: meta_lock.harness.version.clone(),
        mode: if headless { "headless" } else { "interactive" }.into(),
        argv: prep.argv.iter().map(fill).collect(),
        env,
        root: prep.root.clone(),
        prompt,
        paste,
        done: prep.done,
        notes,
        missing_secrets: prep.missing_secrets,
        secret_env: prep.secret_env,
    })
}

/// The built-in agent runs as `hlock meta agent` (hlock's own interpreter), so a job runs,
/// streams and records the same way an external harness's does.
fn prepare_builtin(job: &str, input: &JobInput, meta: Option<&MetaManifest>, meta_lock: &Lockfile, reg: &Registry, ctx: &Ctx, opts: &RunOptions) -> Result<Prepared> {
    let headless = opts.headless.unwrap_or_else(|| meta.is_some_and(MetaManifest::headless));
    let mut notes = Vec::new();
    let builtin = builtin_profile();
    if let Err(e) = preflight(reg, ctx, meta, &builtin, &mut notes) {
        if !opts.dry_run {
            return Err(e);
        }
        notes.push(e.to_string());
    }
    let want = env!("CARGO_PKG_VERSION");
    if meta_lock.harness.version.as_deref() != Some(want) {
        let msg = format!("the meta lock pins hlock {}, this is hlock {want}", meta_lock.harness.version.as_deref().unwrap_or("?"));
        if !opts.allow_version_mismatch {
            return Err(Error::Profile(format!("{msg}; re-pin with `hlock meta pin`, or pass --allow-version-mismatch")));
        }
        notes.push(msg);
    }
    let prompt = render(job, input, meta, reg, ctx, "")?;
    let python = crate::profiles::python_for(None, ctx).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "python3".into());
    let argv = vec![
        python,
        "-m".into(),
        "hlock.cli".into(),
        "meta".into(),
        "agent".into(),
        "--meta-lock".into(),
        input.meta_lock_path.to_string_lossy().into_owned(),
        if headless { "--headless" } else { "--interactive" }.into(),
        "--".into(),
        prompt.clone(),
    ];
    Ok(Prepared {
        job: job.into(),
        harness: BUILTIN.into(),
        harness_name: builtin.name,
        harness_version: meta_lock.harness.version.clone(),
        mode: if headless { "headless" } else { "interactive" }.into(),
        argv,
        env: BTreeMap::new(),
        root: None,
        prompt,
        paste: false,
        done: Vec::new(),
        notes,
        missing_secrets: Vec::new(),
        secret_env: BTreeMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_env_round_trip() {
        let mut env: BTreeMap<String, String> = [
            ("CLAUDE_CONFIG_DIR".to_string(), "/p/.hlock/env/x".to_string()),
            ("XDG_CONFIG_HOME".to_string(), "/p/.hlock/env/y".to_string()),
            (RESTORE_ENV.to_string(), r#"{"CLAUDE_CONFIG_DIR": null, "XDG_CONFIG_HOME": "/home/u/.config"}"#.to_string()),
        ]
        .into();
        restore_env(&mut env);
        assert!(!env.contains_key("CLAUDE_CONFIG_DIR") && !env.contains_key(RESTORE_ENV));
        assert_eq!(env["XDG_CONFIG_HOME"], "/home/u/.config");
        let changed: BTreeMap<String, Option<String>> = [("A".to_string(), None), ("B".to_string(), Some("/x y".to_string()))].into();
        assert_eq!(restore_prefix(&changed), "env -u A 'B=/x y'");
    }

    #[test]
    fn meta_manifest_rules() {
        let m = MetaManifest::from_str("[target]\nharness = \"pi\"\n[run]\nmode = \"headless\"\n[jobs.install]\ninstructions = \"use brew\"\n[jobs.notes]\nprompt = \"write notes\"\nverify = \"true\"\n").unwrap();
        assert_eq!(m.target_harness().as_deref(), Some("pi"));
        assert!(m.headless());
        let names: Vec<String> = jobs(Some(&m)).into_iter().map(|j| j.name).collect();
        assert_eq!(names, ["install", "bootstrap-evals", "update", "environment", "notes"]);
        assert!(MetaManifest::from_str("[jobs.install]\nprompt = \"x\"\n").is_err());
        assert!(MetaManifest::from_str("[jobs.notes]\nverify = \"true\"\n").is_err());
        assert!(MetaManifest::from_str("[run]\nmode = \"yolo\"\n").is_err());
        assert!(job_spec("nope", Some(&m)).is_err());
    }

    #[test]
    fn install_hands_a_desktop_app_to_the_agent_and_leaves_its_config_to_you() {
        let dir = std::env::temp_dir().join(format!("hlock-meta-app-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let project = dir.join("proj");
        let vend = project.join(".hlock/vendor/claude-desktop/claude_desktop_config.json");
        std::fs::create_dir_all(vend.parent().unwrap()).unwrap();
        std::fs::write(&vend, r#"{"mcpServers": {}}"#).unwrap();
        let lock = Lockfile {
            harness: crate::lockfile::Harness { name: "claude-desktop".into(), version: Some("1.0.3".into()), ..Default::default() },
            config: vec![crate::lockfile::ConfigFile { id: "config".into(), path: "{root}/claude_desktop_config.json".into(), format: "json".into(), restore: "pointers".into(), pointers: vec!["/mcpServers".into()], vendored: Some(".hlock/vendor/claude-desktop/claude_desktop_config.json".into()), ..Default::default() }],
            ..Default::default()
        };
        lock.save(&project.join("harness.lock")).unwrap();
        let apps = dir.join("Applications");
        let env: BTreeMap<String, String> = [("HLOCK_OS", "macos"), ("HLOCK_APPS_RUNNING", ""), ("HLOCK_APP_DIRS", apps.to_str().unwrap())].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let ctx = Ctx { home: dir.join("home"), cwd: project.clone(), env, path: vec![] };
        let reg = Registry::builtin();
        let input = JobInput { project: project.clone(), lock_path: project.join("harness.lock"), ..Default::default() };
        // not installed: the agent gets what it needs to install it, and no first launch
        let prompt = render("install", &input, None, &reg, &ctx, "").unwrap();
        assert!(prompt.contains("Claude Desktop is a desktop app") && prompt.contains("brew install --cask claude") && prompt.contains("claude.ai/download"), "{prompt}");
        assert!(prompt.contains("hlock harness show claude-desktop") && prompt.contains("don't need to open the app"), "{prompt}");
        assert!(prompt.contains("don't run `hlock sync --apps` yourself"), "{prompt}");
        assert_eq!(verify("install", &input, None, &reg, &ctx).unwrap().status, "failed");
        // installed: what's left is writing its config, which is the user's call
        let c = apps.join("Claude.app/Contents");
        std::fs::create_dir_all(&c).unwrap();
        std::fs::write(c.join("Info.plist"), "<plist><dict><key>CFBundleShortVersionString</key><string>1.0.3</string></dict></plist>").unwrap();
        let v = verify("install", &input, None, &reg, &ctx).unwrap();
        assert!(v.status == "needs-you" && v.summary.contains("hlock sync --apps"), "{v:?}");
        // with --apps, the agent finishes with it, and then it's done
        let with = JobInput { apps: true, ..input.clone() };
        let prompt = render("install", &with, None, &reg, &ctx, "").unwrap();
        assert!(prompt.contains("hlock sync --apps --yes") && prompt.contains("hlock meta verify install --apps"), "{prompt}");
        assert_eq!(verify("install", &with, None, &reg, &ctx).unwrap().status, "failed");
        let plan = sync::plan(&lock, &input.lock_path, &reg, &ctx, &SyncOptions { apps: true, ..Default::default() }).unwrap();
        for st in plan.steps.iter().filter(|s| s.status == "auto") {
            sync::run_step(st, &ctx).unwrap();
        }
        assert_eq!(verify("install", &with, None, &reg, &ctx).unwrap().status, "verified");
        // and an app can't be the meta harness
        assert!(ineligible(reg.harness("claude-desktop").unwrap()).unwrap().contains("desktop app"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn verify_quotes_the_paths_it_substitutes() {
        let dir = std::env::temp_dir().join(format!("hlock-meta-verify-{}", std::process::id()));
        // a project path with shell syntax in it
        let project = dir.join("p $(touch pwned); x");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("NOTES.md"), "notes").unwrap();
        let m = MetaManifest::from_str("[jobs.notes]\nprompt = \"write notes\"\nverify = \"test -s {project}/NOTES.md\"\n").unwrap();
        let input = JobInput { project: project.clone(), lock_path: project.join("harness.lock"), ..Default::default() };
        let mut ctx = Ctx::at(&project);
        ctx.env.insert("HLOCK_HOME".into(), dir.join("hlock-home").to_string_lossy().into_owned());
        // custom verify command is refused until approved in TrustStore
        assert!(verify("notes", &input, Some(&m), &Registry::builtin(), &ctx).is_err());
        let raw = "test -s {project}/NOTES.md".to_string();
        let exe = crate::trust::backend_executable("meta-verify", "notes", Some(std::slice::from_ref(&raw)), None).unwrap();
        let mut store = crate::trust::TrustStore::default();
        store.approve([&exe]);
        store.save(&ctx).unwrap();
        let v = verify("notes", &input, Some(&m), &Registry::builtin(), &ctx).unwrap();
        assert_eq!(v.status, "verified", "{v:?}");
        assert!(!project.join("pwned").exists() && !dir.join("pwned").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn environment_job_lists_programs_and_checks_each_is_declared_or_ignored() {
        let project = std::env::temp_dir().join(format!("hlock-meta-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&project);
        std::fs::create_dir_all(&project).unwrap();
        let mut lock = Lockfile { kind: Some("pin".into()), ..Default::default() };
        lock.harness.name = "claude-code".into();
        lock.tool.push(crate::lockfile::Tool { name: "fetch".into(), kind: "mcp".into(), command: Some("uvx".into()), args: vec!["mcp-server-fetch".into()], ..Default::default() });
        lock.save(&project.join("harness.lock")).unwrap();
        let manifest = project.join("harness.toml");
        std::fs::write(&manifest, "[project]\nname = \"x\"\n").unwrap();
        let input = JobInput { project: project.clone(), lock_path: project.join("harness.lock"), manifest_path: Some(manifest.clone()), ..Default::default() };
        let (ctx, reg) = (Ctx::at(&project), Registry::builtin());

        let prompt = render("environment", &input, None, &reg, &ctx, "").unwrap();
        assert!(prompt.contains("- uvx (high, missing): mcp fetch. Packages: brew uv, pip uv.") && prompt.contains("hlock meta verify environment"), "{prompt}");
        let v = verify("environment", &input, None, &reg, &ctx).unwrap();
        assert_eq!(v.status, "failed", "{v:?}");
        assert!(v.details[0].starts_with("uvx (high, missing)"), "{v:?}");

        // declared, or ignored: verified
        std::fs::write(&manifest, "[project]\nname = \"x\"\n\n[environment]\npip = [\"uv==0.5.0\"]\n").unwrap();
        let v = verify("environment", &input, None, &reg, &ctx).unwrap();
        assert_eq!((v.status.as_str(), v.summary.as_str()), ("verified", "1 program declared, 0 ignored"));
        std::fs::write(&manifest, "[project]\nname = \"x\"\n\n[environment]\nignore = [\"uvx\"]\n").unwrap();
        assert_eq!(verify("environment", &input, None, &reg, &ctx).unwrap().summary, "0 programs declared, 1 ignored");
        // a manifest that doesn't load fails the check, saying why
        std::fs::write(&manifest, "[environment]\nignore = [\"../x\"]\n").unwrap();
        let v = verify("environment", &input, None, &reg, &ctx).unwrap();
        assert!(v.status == "failed" && v.details[0].contains("ignore entry"), "{v:?}");
        let _ = std::fs::remove_dir_all(&project);
    }

    #[cfg(unix)]
    #[test]
    fn review_reads_only_regular_solution_files() {
        let dir = std::env::temp_dir().join(format!("hlock-meta-review-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sol")).unwrap();
        std::fs::write(dir.join("secret"), "s3cret").unwrap();
        std::os::unix::fs::symlink(dir.join("secret"), dir.join("sol/leak")).unwrap();
        std::fs::write(dir.join("sol/big.txt"), "x".repeat(MAX_SOLUTION_READ * 4)).unwrap();
        assert!(crate::fsutil::read_regular_text(&dir.join("sol/leak"), MAX_SOLUTION_READ).is_err());
        assert_eq!(crate::fsutil::read_regular_text(&dir.join("sol/big.txt"), MAX_SOLUTION_READ).unwrap().len(), MAX_SOLUTION_READ);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_text_escapes_toml_values() {
        let injected = "evil\"\n[jobs.pwn]\nprompt = \"x\"\nverify = \"touch pwned\"";
        let c = Choice {
            harness: BUILTIN.into(),
            model: MetaModel {
                provider: Some("openai".into()),
                name: Some(injected.into()),
                key_env: Some("OPENAI_API_KEY".into()),
                base_url: Some("https://example.com/\"x\n[run]\nmode = \"headless\"".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let text = manifest_text(&c);
        let parsed = MetaManifest::from_str(&text).unwrap();
        assert!(parsed.jobs.is_empty(), "injected table must not be parsed: {:?}", parsed.jobs);
        assert_eq!(parsed.model.name.as_deref(), Some(injected));
        assert_eq!(parsed.model.base_url.as_deref(), c.model.base_url.as_deref());
        assert!(!parsed.headless());
    }

    #[test]
    fn prepare_builtin_separates_prompt_with_double_dash() {
        let dir = std::env::temp_dir().join(format!("hlock-meta-argv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let m = MetaManifest::from_str("[target]\nharness = \"builtin\"\n[model]\nprovider = \"openai\"\nname = \"gpt-5.5\"\n[jobs.dash]\nprompt = \"--help\"\n").unwrap();
        let lock = builtin_lock(&Registry::builtin(), &m, None).unwrap();
        let input = JobInput { project: dir.clone(), lock_path: dir.join("harness.lock"), meta_lock_path: dir.join("harness.meta.lock"), ..Default::default() };
        let mut ctx = Ctx::at(&dir);
        ctx.env.insert("OPENAI_API_KEY".into(), "k".into());
        let prep = prepare("dash", &input, Some(&m), &lock, &Registry::builtin(), &ctx, &RunOptions { dry_run: true, ..Default::default() }).unwrap();
        let len = prep.argv.len();
        assert!(len >= 2 && prep.argv[len - 2] == "--" && prep.argv[len - 1] == prep.prompt, "{:?}", prep.argv);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
