//! Turn `provider/model` into a `Config`: find the provider, where it lives, and its key.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde::Deserialize;
use serde_json::Value;

use super::{auth, Config, Kind};
use crate::models::Known;

/// OpenAI's own API, the `openai` provider's default.
pub const OPENAI_URL: &str = "https://api.openai.com/v1";

struct BuiltIn {
    name: &'static str,
    kind: Kind,
    url: &'static str,
    /// Checked in order before auth.json. The last one is named in errors.
    key_vars: &'static [&'static str],
}

const BUILT_INS: [BuiltIn; 3] = [
    BuiltIn {
        name: "openai",
        kind: Kind::OpenAi,
        url: OPENAI_URL,
        key_vars: &["OPENAI_API_KEY"],
    },
    BuiltIn {
        name: "anthropic",
        kind: Kind::Anthropic,
        url: "https://api.anthropic.com",
        key_vars: &["ANTHROPIC_API_KEY"],
    },
    BuiltIn {
        name: "gemini",
        kind: Kind::Gemini,
        url: "https://generativelanguage.googleapis.com/v1beta",
        key_vars: &["GEMINI_API_KEY"],
    },
];

pub fn built_in(name: &str) -> bool {
    BUILT_INS.iter().any(|b| b.name == name)
}

/// Reads one environment variable.
type Var = Box<dyn Fn(&str) -> Option<String>>;

/// Where keys and overrides come from: the process environment and auth.json.
pub struct Env {
    var: Var,
    auth: PathBuf,
    /// `auth` as errors show it, e.g. `~/.runes/auth.json`.
    shown: String,
}

impl Env {
    /// This process's environment, and `auth.json` in `runes_dir`.
    pub fn process(runes_dir: &Path) -> Self {
        let auth = runes_dir.join("auth.json");
        let home = std::env::var("HOME").unwrap_or_default();
        let full = auth.display().to_string();
        let shown = match full.strip_prefix(&home) {
            Some(rest) if !home.is_empty() => format!("~{rest}"),
            _ => full,
        };
        Self {
            var: Box::new(|k| std::env::var(k).ok()),
            auth,
            shown,
        }
    }

    fn get(&self, name: &str) -> Option<String> {
        (self.var)(name).filter(|v| !v.is_empty())
    }

    /// The first variable set, else the provider's entry in auth.json.
    fn key(&self, vars: &[&str], provider: &str) -> Result<Option<String>, String> {
        match vars.iter().find_map(|v| self.get(v)) {
            Some(k) => Ok(Some(k)),
            None => auth::key(&self.auth, &self.shown, provider),
        }
    }

    fn missing(&self, provider: &str, var: &str) -> String {
        format!(
            "no API key for \"{provider}\". Set {var} or add it to {}",
            self.shown
        )
    }
}

/// A provider added under `providers` in config.json. Only connection fields are read
/// here; `compaction` and `models` belong to the compaction settings.
#[derive(Deserialize)]
struct Conn {
    kind: Option<String>,
    base_url: Option<String>,
    api_key_env: Option<String>,
}

struct Custom {
    base_url: String,
    api_key_env: Option<String>,
}

/// A built-in's entry may move it elsewhere (a proxy, a local mock) and name its own key
/// variable; only `kind` is off limits.
#[derive(Default, Clone)]
struct Override {
    base_url: Option<String>,
    api_key_env: Option<String>,
}

fn check_env(env: &Env) -> Result<(), String> {
    // Gone in 0.5. Ignoring it would quietly send requests meant for a local server to
    // OpenAI instead.
    if env.get("RUNES_BASE_URL").is_some() {
        return Err(r#"RUNES_BASE_URL is no longer read. Put it in ~/.runes/config.json instead: {"providers": {"openai": {"base_url": "..."}}}, then unset it"#.into());
    }
    Ok(())
}

/// Check environment and every entry under `providers` when starting without a model,
/// so a broken config still fails at once.
pub fn validate(
    providers: &BTreeMap<String, Value>,
    env: &Env,
    extensions: &[crate::settings::ExtConfig],
) -> Result<(), String> {
    check_env(env)?;
    entries(providers, extensions)?;
    Ok(())
}

/// The `Config` for `spec` (`provider/model`, or a bare model name for `openai`).
/// Errors are one line, saying what to do.
pub fn resolve(
    spec: &str,
    providers: &BTreeMap<String, Value>,
    env: &Env,
    extensions: &[crate::settings::ExtConfig],
) -> Result<Config, String> {
    check_env(env)?;
    let (customs, overrides) = entries(providers, extensions)?;
    let (name, model) = split(spec)?;
    let config = |kind, base_url: String, api_key: String| Config {
        provider: name.into(),
        kind,
        models: Known::lookup(kind, &base_url, &api_key, model, None),
        base_url,
        api_key,
        model: model.into(),
        no_stream_options: AtomicBool::new(false),
        cache_long: false,
        warned_output_limit: AtomicBool::new(false),
    };

    if let Some(b) = BUILT_INS.iter().find(|b| b.name == name) {
        let o = overrides.get(name).cloned().unwrap_or_default();
        let url = o.base_url;
        let mut vars: Vec<&str> = o.api_key_env.as_deref().into_iter().collect();
        vars.extend(b.key_vars);
        // A built-in pointed elsewhere (a local server, a mock, a proxy) may go without
        // a key; its own API needs one.
        let key = match (env.key(&vars, name)?, &url) {
            (Some(k), _) => k,
            (None, Some(u)) if u.trim_end_matches('/') != b.url => String::new(),
            (None, _) => {
                let named = o
                    .api_key_env
                    .as_deref()
                    .unwrap_or(b.key_vars[b.key_vars.len() - 1]);
                return Err(env.missing(name, named));
            }
        };
        return Ok(config(b.kind, url.unwrap_or_else(|| b.url.into()), key));
    }

    if let Some(c) = customs.get(name) {
        let vars: Vec<&str> = c.api_key_env.iter().map(String::as_str).collect();
        let key = match (env.key(&vars, name)?, &c.api_key_env) {
            (Some(k), _) => k,
            (None, Some(var)) => return Err(env.missing(name, var)),
            // No variable named: fine for local servers like Ollama.
            (None, None) => String::new(),
        };
        return Ok(config(Kind::OpenAi, c.base_url.clone(), key));
    }

    if extensions.iter().any(|e| e.name == name) {
        // The live registration is checked before sending any messages.
        return Ok(config(Kind::Extension, String::new(), String::new()));
    }

    let known: Vec<&str> = BUILT_INS
        .iter()
        .map(|b| b.name)
        .chain(customs.keys().map(String::as_str))
        .collect();
    Err(format!(
        "unknown provider \"{name}\". Known: {}",
        known.join(", ")
    ))
}

/// Split at the first `/`: `openrouter/anthropic/claude` is provider `openrouter`.
fn split(spec: &str) -> Result<(&str, &str), String> {
    let (provider, model) = spec.split_once('/').unwrap_or(("openai", spec));
    if provider.is_empty() || model.is_empty() {
        return Err(format!("model \"{spec}\" should look like provider/model"));
    }
    Ok((provider, model))
}

type Entries = (BTreeMap<String, Custom>, BTreeMap<String, Override>);

/// Check every entry under `providers`, not only the one in use, so a broken config
/// shows up at once. Returns the custom providers and the built-ins' overrides.
fn entries(
    providers: &BTreeMap<String, Value>,
    extensions: &[crate::settings::ExtConfig],
) -> Result<Entries, String> {
    let mut out = BTreeMap::new();
    let mut overrides = BTreeMap::new();
    for (name, value) in providers {
        let conn: Conn = serde_json::from_value(value.clone())
            .map_err(|e| format!("providers.{name} in config.json: {e}"))?;
        if built_in(name) {
            if conn.kind.is_some() {
                return Err(format!(
                    "provider \"{name}\" in config.json clashes with a built-in name"
                ));
            }
            overrides.insert(
                name.clone(),
                Override {
                    base_url: conn.base_url.filter(|u| !u.is_empty()),
                    api_key_env: conn.api_key_env.filter(|v| !v.is_empty()),
                },
            );
            continue;
        }
        if extensions.iter().any(|e| &e.name == name) {
            if conn.kind.is_some() || conn.base_url.is_some() || conn.api_key_env.is_some() {
                return Err(format!(
                    "provider {name:?} clashes with an enabled extension"
                ));
            }
            // Extension providers may have per-model compaction settings, not API settings.
            continue;
        }
        match conn.kind.as_deref() {
            Some("openai") => {}
            Some(other) => {
                return Err(format!(
                    "provider \"{name}\" in config.json has unknown kind \"{other}\"; \
                     only \"openai\" for now"
                ))
            }
            None => {
                return Err(format!(
                    "provider \"{name}\" in config.json needs \"kind\": \"openai\""
                ))
            }
        }
        let Some(base_url) = conn.base_url.filter(|u| !u.is_empty()) else {
            return Err(format!(
                "provider \"{name}\" in config.json needs \"base_url\""
            ));
        };
        out.insert(
            name.clone(),
            Custom {
                base_url,
                api_key_env: conn.api_key_env.filter(|v| !v.is_empty()),
            },
        );
    }
    Ok((out, overrides))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn resolve(
        spec: &str,
        providers: &BTreeMap<String, Value>,
        env: &Env,
    ) -> Result<Config, String> {
        super::resolve(spec, providers, env, &[])
    }

    fn env(vars: &[(&str, &str)]) -> Env {
        let vars: BTreeMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Env {
            var: Box::new(move |k| vars.get(k).cloned()),
            auth: PathBuf::from("/nonexistent/runes-test/auth.json"),
            shown: "~/.runes/auth.json".into(),
        }
    }

    fn providers(v: Value) -> BTreeMap<String, Value> {
        serde_json::from_value(v).unwrap()
    }

    fn none() -> BTreeMap<String, Value> {
        BTreeMap::new()
    }

    #[test]
    fn a_bare_name_means_openai_as_today() {
        let cfg = resolve("gpt-4o-mini", &none(), &env(&[("OPENAI_API_KEY", "sk-1")])).unwrap();
        assert_eq!(cfg.spec(), "openai/gpt-4o-mini");
        assert_eq!(cfg.kind, Kind::OpenAi);
        assert_eq!(cfg.base_url, OPENAI_URL);
        assert_eq!(cfg.api_key, "sk-1");
    }

    #[test]
    fn runes_api_key_is_no_longer_read() {
        let e = env(&[("RUNES_API_KEY", "a")]);
        assert_eq!(
            resolve("gpt-4o-mini", &none(), &e).unwrap_err(),
            "no API key for \"openai\". Set OPENAI_API_KEY or add it to ~/.runes/auth.json"
        );
    }

    #[test]
    fn runes_base_url_is_refused_with_the_fix() {
        let e = env(&[
            ("RUNES_BASE_URL", "http://localhost:11434/v1"),
            ("OPENAI_API_KEY", "b"),
        ]);
        assert_eq!(
            resolve("qwen3", &none(), &e).unwrap_err(),
            r#"RUNES_BASE_URL is no longer read. Put it in ~/.runes/config.json instead: {"providers": {"openai": {"base_url": "..."}}}, then unset it"#
        );
    }

    #[test]
    fn the_model_splits_at_the_first_slash() {
        let p = providers(json!({
            "openrouter": {"kind": "openai", "base_url": "https://openrouter.ai/api/v1",
                           "api_key_env": "OPENROUTER_API_KEY"}
        }));
        let e = env(&[("OPENROUTER_API_KEY", "or-1")]);
        let cfg = resolve("openrouter/anthropic/claude-sonnet-5-5", &p, &e).unwrap();
        assert_eq!(cfg.provider, "openrouter");
        assert_eq!(cfg.model, "anthropic/claude-sonnet-5-5");
        assert_eq!(cfg.kind, Kind::OpenAi);
        assert_eq!(cfg.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(cfg.api_key, "or-1");
    }

    #[test]
    fn built_ins_need_their_key() {
        let e = env(&[("ANTHROPIC_API_KEY", "sk-ant")]);
        let cfg = resolve("anthropic/claude-sonnet-5-5", &none(), &e).unwrap();
        assert_eq!(cfg.kind, Kind::Anthropic);
        assert_eq!(cfg.api_key, "sk-ant");
        assert_eq!(cfg.base_url, "https://api.anthropic.com");

        assert_eq!(
            resolve("gemini/gemini-3-pro", &none(), &env(&[])).unwrap_err(),
            "no API key for \"gemini\". Set GEMINI_API_KEY or add it to ~/.runes/auth.json"
        );
        assert_eq!(
            resolve("gpt-4o-mini", &none(), &env(&[])).unwrap_err(),
            "no API key for \"openai\". Set OPENAI_API_KEY or add it to ~/.runes/auth.json"
        );
    }

    #[test]
    fn custom_providers_without_a_key_variable_send_none() {
        let p = providers(
            json!({"ollama": {"kind": "openai", "base_url": "http://localhost:11434/v1"}}),
        );
        let cfg = resolve("ollama/qwen3", &p, &env(&[])).unwrap();
        assert_eq!(cfg.api_key, "");

        let p = providers(
            json!({"corp": {"kind": "openai", "base_url": "https://x/v1",
                                          "api_key_env": "CORP_KEY"}}),
        );
        assert_eq!(
            resolve("corp/m", &p, &env(&[])).unwrap_err(),
            "no API key for \"corp\". Set CORP_KEY or add it to ~/.runes/auth.json"
        );
    }

    #[test]
    fn unknown_providers_list_the_known_ones() {
        let p = providers(json!({
            "ollama": {"kind": "openai", "base_url": "http://localhost:11434/v1"},
            "openrouter": {"kind": "openai", "base_url": "https://openrouter.ai/api/v1"}
        }));
        assert_eq!(
            resolve("gemni/x", &p, &env(&[])).unwrap_err(),
            "unknown provider \"gemni\". Known: openai, anthropic, gemini, ollama, openrouter"
        );
    }

    #[test]
    fn a_built_in_can_be_moved_elsewhere_in_config() {
        let p = providers(json!({
            "anthropic": {"base_url": "http://127.0.0.1:8799"},
            "gemini": {"base_url": "https://gateway.corp/gemini", "api_key_env": "CORP_GEMINI"}
        }));
        // A mock or local server: no key needed.
        let cfg = resolve("anthropic/mock", &p, &env(&[])).unwrap();
        assert_eq!(cfg.base_url, "http://127.0.0.1:8799");
        assert_eq!(cfg.api_key, "");

        // A gateway with its own key variable, checked before GEMINI_API_KEY.
        let e = env(&[("CORP_GEMINI", "corp"), ("GEMINI_API_KEY", "g")]);
        let cfg = resolve("gemini/gemini-3-pro", &p, &e).unwrap();
        assert_eq!(cfg.base_url, "https://gateway.corp/gemini");
        assert_eq!(cfg.api_key, "corp");

        // A local OpenAI-compatible server, like Ollama, as `openai`.
        let p = providers(json!({"openai": {"base_url": "http://localhost:11434/v1"}}));
        let cfg = resolve("qwen3", &p, &env(&[])).unwrap();
        assert_eq!(cfg.base_url, "http://localhost:11434/v1");
        assert_eq!(cfg.api_key, "");
    }

    #[test]
    fn a_built_ins_own_key_variable_is_named_when_missing() {
        let p = providers(json!({"anthropic": {"api_key_env": "CORP_KEY"}}));
        assert_eq!(
            resolve("anthropic/claude-x", &p, &env(&[])).unwrap_err(),
            "no API key for \"anthropic\". Set CORP_KEY or add it to ~/.runes/auth.json"
        );
    }

    #[test]
    fn a_kind_on_a_built_in_is_a_clash() {
        let ok = providers(json!({"openai": {"compaction": {"keep_tokens": 1000}, "models": {}}}));
        assert!(resolve("gpt-4o-mini", &ok, &env(&[("OPENAI_API_KEY", "k")])).is_ok());

        let clash = providers(json!({"openai": {"kind": "openai"}}));
        assert_eq!(
            resolve("gpt-4o-mini", &clash, &env(&[("OPENAI_API_KEY", "k")])).unwrap_err(),
            "provider \"openai\" in config.json clashes with a built-in name"
        );
    }

    #[test]
    fn broken_custom_entries_fail_even_when_unused() {
        let cases = [
            (
                json!({"x": {"base_url": "http://x"}}),
                "provider \"x\" in config.json needs \"kind\": \"openai\"",
            ),
            (
                json!({"x": {"kind": "openai"}}),
                "provider \"x\" in config.json needs \"base_url\"",
            ),
            (
                json!({"x": {"kind": "grpc", "base_url": "http://x"}}),
                "provider \"x\" in config.json has unknown kind \"grpc\"; only \"openai\" for now",
            ),
        ];
        for (p, want) in cases {
            let e = env(&[("OPENAI_API_KEY", "k")]);
            assert_eq!(resolve("gpt-4o-mini", &providers(p), &e).unwrap_err(), want);
        }
    }

    #[cfg(unix)]
    #[test]
    fn auth_json_is_used_when_no_variable_is_set() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("runes-resolve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = dir.join("auth.json");
        std::fs::write(&auth, r#"{"anthropic": {"api_key": "from-file"}}"#).unwrap();
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600)).unwrap();
        let with = |vars: &[(&str, &str)]| Env {
            auth: auth.clone(),
            ..env(vars)
        };

        let cfg = resolve("anthropic/claude-sonnet-5-5", &none(), &with(&[])).unwrap();
        assert_eq!(cfg.api_key, "from-file");
        let e = with(&[("ANTHROPIC_API_KEY", "from-env")]);
        let cfg = resolve("anthropic/claude-sonnet-5-5", &none(), &e).unwrap();
        assert_eq!(cfg.api_key, "from-env", "variables win over the file");
    }

    #[test]
    fn malformed_names_are_rejected() {
        for spec in ["openai/", "/gpt-4o"] {
            assert_eq!(
                resolve(spec, &none(), &env(&[])).unwrap_err(),
                format!("model \"{spec}\" should look like provider/model")
            );
        }
    }
}
