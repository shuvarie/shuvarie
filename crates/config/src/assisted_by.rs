//! `assisted-by { … }` — the format of the `Assisted-By:` trailer the
//! `/assisted-by` command shows and copies.
//!
//! The format is a [Minijinja](https://docs.rs/minijinja) template rendered
//! over the session's per-model usage. The default template renders the
//! standard disclosure line `Assisted-By: Shuvarie:<model-code>[, <model-code>…]`.

use minijinja::value::Value;
use minijinja::{Environment, UndefinedBehavior, context};

/// The agent name every trailer attributes Shuvarie's models to.
pub const AGENT_NAME: &str = "Shuvarie";

/// The default format template: `Assisted-By: <agent>:<model-code>[,
/// <model-code>…]`.
pub const DEFAULT_FORMAT: &str = "Assisted-By: {{ agent }}:{{ codes | join(\", \") }}";

/// `assisted-by { format "…" }` — how the `Assisted-By:` trailer is rendered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssistedByConfig {
    /// A Minijinja template rendered by [`AssistedByConfig::render`]. `None`
    /// uses [`DEFAULT_FORMAT`].
    pub format: Option<String>,
}

/// One model use as the assisted-by template sees it.
pub struct AssistedByModel<'a> {
    /// The model's assisted-by code (`model[:variant]`), or the configured
    /// model id for a custom model.
    pub code: &'a str,
    /// The non-Default scene that first used the model, if any (`none` in the
    /// template for the built-in Default scene).
    pub scene: Option<&'a str>,
}

impl AssistedByConfig {
    /// The template in effect: the configured format, else [`DEFAULT_FORMAT`].
    pub fn template(&self) -> &str {
        self.format.as_deref().unwrap_or(DEFAULT_FORMAT)
    }

    /// Renders the trailer for `models`, in first-use order. The template
    /// sees:
    ///
    /// - `agent`: always [`AGENT_NAME`] (`Shuvarie`);
    /// - `models`: each use as `{ code, scene }`, with `scene` none for the
    ///   built-in Default scene;
    /// - `codes`: each use's `code`, as a list of strings.
    ///
    /// An empty `models` list renders nothing.
    pub fn render(&self, models: &[AssistedByModel<'_>]) -> Result<String, String> {
        if models.is_empty() {
            return Ok(String::new());
        }
        render_template(self.template(), models)
    }
}

/// The Minijinja environment the trailer renders under. Strict undefined
/// behavior turns a template typo into a parse error rather than silently
/// dropping the value.
fn environment() -> Environment<'static> {
    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    env
}

/// Builds the template context for `models`.
fn context_for(models: &[AssistedByModel<'_>]) -> Value {
    let models_value: Value = models
        .iter()
        .map(|model| {
            Value::from_pairs([
                ("code", Value::from(model.code)),
                ("scene", Value::from(model.scene)),
            ])
        })
        .collect();
    let codes_value: Value = models.iter().map(|model| Value::from(model.code)).collect();
    context! {
        agent => AGENT_NAME,
        models => models_value,
        codes => codes_value,
    }
}

fn render_template(template: &str, models: &[AssistedByModel<'_>]) -> Result<String, String> {
    environment()
        .render_str(template, context_for(models))
        .map_err(|error| error.to_string())
}

/// Validates a format template: its syntax and a render against a sample
/// usage (so a misspelled variable is rejected at config-parse time). Only the
/// error text is returned; it names the problem for the KDL diagnostic.
pub fn validate_format(template: &str) -> Result<(), String> {
    let env = environment();
    env.template_from_str(template)
        .map_err(|error| error.to_string())?;
    let sample = [AssistedByModel {
        code: "model",
        scene: Some("Scene"),
    }];
    render_template(template, &sample).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models<'a>() -> [AssistedByModel<'a>; 2] {
        [
            AssistedByModel {
                code: "glm-5.3-flash",
                scene: None,
            },
            AssistedByModel {
                code: "deepseek-v4",
                scene: Some("Plan"),
            },
        ]
    }

    #[test]
    fn default_format_renders_the_agent_and_model_codes() {
        let rendered = AssistedByConfig::default().render(&models()).unwrap();
        assert_eq!(rendered, "Assisted-By: Shuvarie:glm-5.3-flash, deepseek-v4");
    }

    #[test]
    fn empty_usage_renders_nothing() {
        assert_eq!(AssistedByConfig::default().render(&[]).unwrap(), "");
    }

    #[test]
    fn custom_format_sees_codes_and_scenes() {
        let config = AssistedByConfig {
            format: Some(
                "Assisted-By: {{ agent }}{% for model in models %}{% if model.scene %} \
                 {{ model.code }} ({{ model.scene }}){% else %} {{ model.code }}{% endif %}\
                 {% if not loop.last %},{% endif %}{% endfor %}"
                    .to_string(),
            ),
        };
        assert_eq!(
            config.render(&models()).unwrap(),
            "Assisted-By: Shuvarie glm-5.3-flash, deepseek-v4 (Plan)"
        );
    }

    #[test]
    fn join_filter_can_read_the_model_attribute() {
        let config = AssistedByConfig {
            format: Some("{{ models | join(\", \", attribute=\"code\") }}".to_string()),
        };
        assert_eq!(
            config.render(&models()).unwrap(),
            "glm-5.3-flash, deepseek-v4"
        );
    }

    #[test]
    fn validate_rejects_a_malformed_template() {
        let error = validate_format("{{ agent ").unwrap_err();
        assert!(!error.is_empty());
    }

    #[test]
    fn validate_rejects_an_unknown_variable() {
        let error = validate_format("{{ modle }}").unwrap_err();
        assert!(
            error.contains("undefined") || error.contains("modle"),
            "{error}"
        );
    }

    #[test]
    fn validate_accepts_the_default_and_scene_templates() {
        validate_format(DEFAULT_FORMAT).unwrap();
        validate_format("{{ agent }}:{{ codes | join(\", \") }}").unwrap();
        validate_format(
            "{% for model in models %}{{ model.code }}{% if model.scene %} \
             ({{ model.scene }}){% endif %}{% endfor %}",
        )
        .unwrap();
    }
}
