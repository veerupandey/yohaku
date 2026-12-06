use anyhow::{ensure, Context, Result};
use kageha_models::{catalog::completion_url, codex, Provider};
use url::Url;

pub(crate) const OPENAI_MODEL: &str = "gpt-6.1-terra";
const ANTHROPIC_MODEL: &str = "claude-sonnet-5-5";
const OPENAI_URL: &str = "https://api.openai.com/v1";
const ANTHROPIC_URL: &str = "https://api.anthropic.com/v1";

pub(crate) fn configured() -> Result<Provider> {
    let provider = settings(|name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    })?;
    if provider.protocol == "codex_app_server" {
        ensure!(
            codex::available(&provider.model),
            "Configure OpenAI, an OpenAI-compatible endpoint, or Anthropic, or run codex login with ChatGPT on this worker. A Codex login must offer model {} (override with CODEX_MODEL).",
            provider.model
        );
    }
    Ok(provider)
}

fn settings(env: impl Fn(&str) -> Option<String>) -> Result<Provider> {
    let url = env("YOHAKU_MODEL_URL");
    let openai_base = env("OPENAI_BASE_URL");
    let openai_key = env("OPENAI_API_KEY");
    let anthropic_key = env("ANTHROPIC_API_KEY");
    let protocol = env("YOHAKU_MODEL_PROTOCOL").unwrap_or_else(|| {
        if url.as_deref() == Some("codex://local") {
            "codex_app_server"
        } else if url.is_some() || openai_base.is_some() {
            "openai_compat"
        } else if openai_key.is_some() {
            "openai_responses"
        } else if anthropic_key.is_some() {
            "anthropic_compat"
        } else {
            "codex_app_server"
        }
        .to_owned()
    });
    let custom = url.is_some() || openai_base.is_some();
    let model = env("YOHAKU_MODEL_NAME");
    let key = env("YOHAKU_MODEL_KEY");
    let (url, key, model) = match protocol.as_str() {
        "codex_app_server" => (
            url.unwrap_or_else(|| "codex://local".into()),
            key.unwrap_or_default(),
            model
                .or_else(|| env("CODEX_MODEL"))
                .unwrap_or_else(|| OPENAI_MODEL.into()),
        ),
        "openai_responses" | "openai_compat" => {
            let model = model.or_else(|| env("OPENAI_MODEL"));
            let model = if custom && protocol == "openai_compat" {
                model
                    .context("Set OPENAI_MODEL or YOHAKU_MODEL_NAME for the compatible endpoint")?
            } else {
                model.unwrap_or_else(|| OPENAI_MODEL.into())
            };
            let legacy_url = url.is_some();
            let url = endpoint(url, openai_base, OPENAI_URL, &protocol)?;
            let official = host_is(&url, "api.openai.com");
            let key = key.or_else(|| (!legacy_url || official).then_some(openai_key).flatten());
            ensure!(
                !official || key.is_some(),
                "Set OPENAI_API_KEY or YOHAKU_MODEL_KEY for OpenAI"
            );
            (url, key.unwrap_or_default(), model)
        }
        "anthropic_compat" => {
            let legacy_url = url.is_some();
            let url = endpoint(url, env("ANTHROPIC_BASE_URL"), ANTHROPIC_URL, &protocol)?;
            let official = host_is(&url, "api.anthropic.com");
            let key = key.or_else(|| (!legacy_url || official).then_some(anthropic_key).flatten());
            ensure!(
                !official || key.is_some(),
                "Set ANTHROPIC_API_KEY or YOHAKU_MODEL_KEY for Anthropic"
            );
            let model = model
                .or_else(|| env("ANTHROPIC_MODEL"))
                .unwrap_or_else(|| ANTHROPIC_MODEL.into());
            (url, key.unwrap_or_default(), model)
        }
        _ => anyhow::bail!("Unsupported YOHAKU_MODEL_PROTOCOL"),
    };
    let provider = Provider {
        url,
        key,
        model,
        protocol,
    };
    provider.validate()?;
    Ok(provider)
}

fn endpoint(
    url: Option<String>,
    base: Option<String>,
    fallback: &str,
    protocol: &str,
) -> Result<String> {
    if let Some(url) = url {
        return Ok(url);
    }
    Ok(completion_url(
        base.as_deref().unwrap_or(fallback),
        protocol,
    )?)
}

fn host_is(url: &str, host: &str) -> bool {
    Url::parse(url).is_ok_and(|url| url.host_str() == Some(host))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(vars: &[(&str, &str)]) -> Result<Provider> {
        settings(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn selects_provider_from_standard_settings() {
        let openai = provider(&[("OPENAI_API_KEY", "openai"), ("OPENAI_MODEL", "custom")]).unwrap();
        assert_eq!(openai.protocol, "openai_responses");
        assert_eq!(openai.url, "https://api.openai.com/v1/responses");
        assert_eq!(openai.model, "custom");
        assert_eq!(openai.key, "openai");

        let compatible = provider(&[
            ("OPENAI_BASE_URL", "http://127.0.0.1:8080/v1"),
            ("OPENAI_MODEL", "local-model"),
        ])
        .unwrap();
        assert_eq!(compatible.protocol, "openai_compat");
        assert_eq!(compatible.url, "http://127.0.0.1:8080/v1/chat/completions");
        assert!(compatible.key.is_empty());

        let anthropic = provider(&[("ANTHROPIC_API_KEY", "anthropic")]).unwrap();
        assert_eq!(anthropic.protocol, "anthropic_compat");
        assert_eq!(anthropic.url, "https://api.anthropic.com/v1/messages");
        assert_eq!(anthropic.key, "anthropic");

        let codex = provider(&[
            ("YOHAKU_MODEL_PROTOCOL", "codex_app_server"),
            ("OPENAI_API_KEY", "unused"),
            ("CODEX_MODEL", "signed-in-model"),
        ])
        .unwrap();
        assert_eq!(codex.url, "codex://local");
        assert_eq!(codex.model, "signed-in-model");
        assert!(codex.key.is_empty());
    }

    #[test]
    fn requires_complete_settings_and_preserves_legacy_endpoint_auth() {
        assert!(provider(&[("YOHAKU_MODEL_PROTOCOL", "openai_responses")]).is_err());
        assert!(provider(&[("YOHAKU_MODEL_PROTOCOL", "anthropic_compat")]).is_err());
        assert!(provider(&[("OPENAI_BASE_URL", "http://127.0.0.1:8080/v1")]).is_err());
        let legacy = provider(&[
            ("YOHAKU_MODEL_URL", "http://127.0.0.1:8080/custom"),
            ("YOHAKU_MODEL_NAME", "local-model"),
            ("OPENAI_API_KEY", "unrelated"),
        ])
        .unwrap();
        assert_eq!(legacy.url, "http://127.0.0.1:8080/custom");
        assert!(legacy.key.is_empty());
    }
}
