//! Rendering the `/assisted-by` trailer from the session's per-model usage and
//! the configured format template.

use shuvarie_config::{AssistedByConfig, AssistedByModel};

use crate::session::ModelUsage;

/// Renders the `Assisted-By:` trailer for `models` with `config`'s format
/// template (the built-in default when unset). A template that fails at render
/// time falls back to the default format, so the popup always has a usable
/// line; config parsing rejects malformed templates before they get here.
/// Empty usage renders nothing.
pub fn render(config: &AssistedByConfig, models: &[ModelUsage]) -> String {
    let views: Vec<AssistedByModel<'_>> = models
        .iter()
        .map(|usage| AssistedByModel {
            code: &usage.code,
            scene: usage.scene.as_deref(),
        })
        .collect();
    config.render(&views).unwrap_or_else(|_| {
        AssistedByConfig::default()
            .render(&views)
            .unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(code: &str, scene: Option<&str>) -> ModelUsage {
        ModelUsage {
            code: code.to_string(),
            scene: scene.map(str::to_string),
        }
    }

    #[test]
    fn renders_the_default_trailer_when_no_format_is_configured() {
        let models = [
            usage("glm-5.3-flash", None),
            usage("deepseek-v4", Some("Plan")),
        ];
        assert_eq!(
            render(&AssistedByConfig::default(), &models),
            "Assisted-By: Shuvarie:glm-5.3-flash, deepseek-v4"
        );
    }

    #[test]
    fn renders_a_custom_format_with_the_scene() {
        let config = AssistedByConfig {
            format: Some(
                "Assisted-By: {{ agent }}:{{ models | join(\", \", attribute=\"code\") }} \
                 ({{ models[1].scene }})"
                    .to_string(),
            ),
        };
        let models = [
            usage("glm-5.3-flash", None),
            usage("deepseek-v4", Some("Plan")),
        ];
        assert_eq!(
            render(&config, &models),
            "Assisted-By: Shuvarie:glm-5.3-flash, deepseek-v4 (Plan)"
        );
    }

    #[test]
    fn a_failing_template_falls_back_to_the_default() {
        // A programmatically constructed config can bypass parse-time
        // validation; the popup still gets a usable trailer.
        let config = AssistedByConfig {
            format: Some("{{ models[99].code }}".to_string()),
        };
        let models = [usage("glm-5.3-flash", None)];
        assert_eq!(
            render(&config, &models),
            "Assisted-By: Shuvarie:glm-5.3-flash"
        );
    }

    #[test]
    fn empty_usage_renders_nothing() {
        assert_eq!(render(&AssistedByConfig::default(), &[]), "");
    }
}
