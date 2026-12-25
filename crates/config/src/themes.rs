//! Theme config: roles, palette, per-name/variant definitions, and
//! resolution against the built-in themes.

mod builtin;

use std::collections::BTreeMap;

/// An RGB color: `(red, green, blue)`, each channel `0..=255`.
pub type Rgb = (u8, u8, u8);

/// The palette role names a `theme` node may set, in the order the TUI uses
/// them. A role a theme does not name keeps the built-in Faerun value. The
/// trailing `code-*` roles feed the markdown/code renderer palette (chat
/// prose, fenced code, diff coloring); unset code roles keep the Faerun
/// renderer values.
pub const THEME_ROLES: [&str; 26] = [
    "bg",
    "surface",
    "surface-focused",
    "overlay",
    "accent",
    "accent-bg",
    "selection",
    "text",
    "text-dim",
    "text-muted",
    "prompt-bg",
    "running-bg",
    "success-bg",
    "warning-bg",
    "error-bg",
    "diff-add-bg",
    "diff-add-emph-bg",
    "diff-del-bg",
    "diff-del-emph-bg",
    "success",
    "warning",
    "error",
    "code-keyword",
    "code-string",
    "code-type",
    "code-function",
];

/// The terminal appearance a theme definition targets — the `mode` value of
/// a `theme` node and the terminal background state detected at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeVariant {
    #[default]
    Dark,
    Light,
}

impl ThemeVariant {
    /// The kebab-case `mode` value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    /// Parses a `mode` value.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }
}

impl std::fmt::Display for ThemeVariant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The resolved palette the TUI paints with, one field per palette role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeColors {
    pub bg: Rgb,
    pub surface: Rgb,
    pub surface_focused: Rgb,
    pub overlay: Rgb,
    pub accent: Rgb,
    pub accent_bg: Rgb,
    pub selection: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_muted: Rgb,
    pub prompt_bg: Rgb,
    pub running_bg: Rgb,
    pub success_bg: Rgb,
    pub warning_bg: Rgb,
    pub error_bg: Rgb,
    pub diff_add_bg: Rgb,
    pub diff_add_emph_bg: Rgb,
    pub diff_del_bg: Rgb,
    pub diff_del_emph_bg: Rgb,
    pub success: Rgb,
    pub warning: Rgb,
    pub error: Rgb,
    /// The markdown/code renderer: keywords (and the fence-side tag hues).
    pub code_keyword: Rgb,
    /// The markdown/code renderer: string literals.
    pub code_string: Rgb,
    /// The markdown/code renderer: types, class names, links.
    pub code_type: Rgb,
    /// The markdown/code renderer: function names and calls.
    pub code_function: Rgb,
}

impl ThemeColors {
    /// Overwrites every role the theme defines.
    fn apply(&mut self, colors: &BTreeMap<String, Rgb>) {
        for (role, value) in colors {
            match role.as_str() {
                "bg" => self.bg = *value,
                "surface" => self.surface = *value,
                "surface-focused" => self.surface_focused = *value,
                "overlay" => self.overlay = *value,
                "accent" => self.accent = *value,
                "accent-bg" => self.accent_bg = *value,
                "selection" => self.selection = *value,
                "text" => self.text = *value,
                "text-dim" => self.text_dim = *value,
                "text-muted" => self.text_muted = *value,
                "prompt-bg" => self.prompt_bg = *value,
                "running-bg" => self.running_bg = *value,
                "success-bg" => self.success_bg = *value,
                "warning-bg" => self.warning_bg = *value,
                "error-bg" => self.error_bg = *value,
                "diff-add-bg" => self.diff_add_bg = *value,
                "diff-add-emph-bg" => self.diff_add_emph_bg = *value,
                "diff-del-bg" => self.diff_del_bg = *value,
                "diff-del-emph-bg" => self.diff_del_emph_bg = *value,
                "success" => self.success = *value,
                "warning" => self.warning = *value,
                "error" => self.error = *value,
                "code-keyword" => self.code_keyword = *value,
                "code-string" => self.code_string = *value,
                "code-type" => self.code_type = *value,
                "code-function" => self.code_function = *value,
                _ => {}
            }
        }
    }
}

/// `themes { … }` — the named themes: per-theme palette overrides over the
/// built-in Faerun colors. The built-in themes (Faerun, Tokyo Night,
/// Kanagawa, Ayu, One, Sha-Chi) are code, not config; this section only
/// defines named themes on top of (or shadowing) them per name and variant.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThemesConfig {
    /// The defined themes, keyed by name and optional variant name.
    pub themes: BTreeMap<(String, Option<String>), ThemeDef>,
}

impl ThemesConfig {
    /// Parses a standalone `themes` document (the same format as the config
    /// section, as used by `themes.d` drop-ins). Top-level `themes` nodes
    /// stack key-wise; same-level conflicts are only decided across sources,
    /// by [`Config::load_themes`].
    pub fn from_kdl(contents: &str) -> crate::Result<Self> {
        let mut themes = Self::default();
        for source in crate::config_kdl::themes_from_document(contents)? {
            themes.stack(source);
        }
        Ok(themes)
    }

    /// Stacks `higher` over `self`: each theme definition merges its colors
    /// key-wise so a layer can extend a theme defined elsewhere without
    /// hiding it.
    pub fn stack(&mut self, higher: ThemesConfig) {
        for (key, theme) in higher.themes {
            match self.themes.get_mut(&key) {
                Some(lower) => lower.merge(theme),
                None => {
                    self.themes.insert(key, theme);
                }
            }
        }
    }

    /// The theme with the given name: its base definition (no variant).
    pub fn theme(&self, name: &str) -> Option<&ThemeDef> {
        self.themes.get(&(name.to_string(), None))
    }

    /// Every definition of the theme with the given name, base definition
    /// first (the map orders `None` before `Some`, so variants follow in
    /// alphabetical order).
    pub fn defs(&self, name: &str) -> Vec<&ThemeDef> {
        self.themes
            .iter()
            .filter(|(key, _)| key.0 == name)
            .map(|(_, def)| def)
            .collect()
    }
}

/// One named theme definition: palette overrides keyed by role (`accent`,
/// `bg`, …) plus the optional variant it targets and the terminal mode it
/// paints for. Unset roles keep the built-in Faerun values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThemeDef {
    pub colors: BTreeMap<String, Rgb>,

    /// The variant this definition targets; `None` is the theme's base
    /// definition. Part of the definition's key, never overridden by merges.
    pub variant: Option<String>,

    /// The terminal mode this definition paints for — how auto-detection
    /// picks among a theme's definitions when no explicit variant is set.
    pub mode: ThemeVariant,
}

impl ThemeDef {
    fn merge(&mut self, higher: ThemeDef) {
        self.colors.extend(higher.colors);
        self.mode = higher.mode;
    }

    /// The built-in theme definitions with their family names, consulted when
    /// no user definition shadows them per name and variant: each family's
    /// base definition first, then its variants.
    pub fn builtins() -> Vec<(&'static str, ThemeDef)> {
        let def = |colors: ThemeColors, variant: Option<&str>, mode: ThemeVariant| ThemeDef {
            colors: all_roles(colors),
            variant: variant.map(str::to_string),
            mode,
        };
        vec![
            (
                "Faerun",
                def(ThemeColors::faerun(), None, ThemeVariant::Dark),
            ),
            (
                "Faerun",
                def(ThemeColors::faerun(), Some("dark"), ThemeVariant::Dark),
            ),
            (
                "Faerun",
                def(
                    ThemeColors::faerun_light(),
                    Some("light"),
                    ThemeVariant::Light,
                ),
            ),
            // Tokyo Night: night is the default dark style, storm the
            // alternate dark one, day the light one.
            (
                "Tokyo Night",
                def(ThemeColors::tokyo_night_night(), None, ThemeVariant::Dark),
            ),
            (
                "Tokyo Night",
                def(
                    ThemeColors::tokyo_night_night(),
                    Some("night"),
                    ThemeVariant::Dark,
                ),
            ),
            (
                "Tokyo Night",
                def(
                    ThemeColors::tokyo_night_storm(),
                    Some("storm"),
                    ThemeVariant::Dark,
                ),
            ),
            (
                "Tokyo Night",
                def(
                    ThemeColors::tokyo_night_day(),
                    Some("day"),
                    ThemeVariant::Light,
                ),
            ),
            // Kanagawa: wave the default dark theme, dragon the darker
            // one, lotus the light one.
            (
                "Kanagawa",
                def(ThemeColors::kanagawa_wave(), None, ThemeVariant::Dark),
            ),
            (
                "Kanagawa",
                def(
                    ThemeColors::kanagawa_wave(),
                    Some("wave"),
                    ThemeVariant::Dark,
                ),
            ),
            (
                "Kanagawa",
                def(
                    ThemeColors::kanagawa_dragon(),
                    Some("dragon"),
                    ThemeVariant::Dark,
                ),
            ),
            (
                "Kanagawa",
                def(
                    ThemeColors::kanagawa_lotus(),
                    Some("lotus"),
                    ThemeVariant::Light,
                ),
            ),
            (
                "Ayu",
                def(ThemeColors::ayu_dark(), None, ThemeVariant::Dark),
            ),
            (
                "Ayu",
                def(ThemeColors::ayu_dark(), Some("dark"), ThemeVariant::Dark),
            ),
            (
                "Ayu",
                def(ThemeColors::ayu_light(), Some("light"), ThemeVariant::Light),
            ),
            (
                "One",
                def(ThemeColors::one_dark(), None, ThemeVariant::Dark),
            ),
            (
                "One",
                def(ThemeColors::one_dark(), Some("dark"), ThemeVariant::Dark),
            ),
            (
                "One",
                def(ThemeColors::one_light(), Some("light"), ThemeVariant::Light),
            ),
            // Sha-Chi: the ink-and-cinnabar look of Phantom Blade Zero, dark
            // by default with the light one washed onto paper.
            (
                "Sha-Chi",
                def(ThemeColors::sha_chi_dark(), None, ThemeVariant::Dark),
            ),
            (
                "Sha-Chi",
                def(
                    ThemeColors::sha_chi_dark(),
                    Some("dark"),
                    ThemeVariant::Dark,
                ),
            ),
            (
                "Sha-Chi",
                def(
                    ThemeColors::sha_chi_light(),
                    Some("light"),
                    ThemeVariant::Light,
                ),
            ),
        ]
    }
}

/// Every palette role mapped to its color, for materializing a built-in
/// palette as a [`ThemeDef`].
fn all_roles(colors: ThemeColors) -> BTreeMap<String, Rgb> {
    let mut roles = BTreeMap::new();
    roles.insert("bg".to_string(), colors.bg);
    roles.insert("surface".to_string(), colors.surface);
    roles.insert("surface-focused".to_string(), colors.surface_focused);
    roles.insert("overlay".to_string(), colors.overlay);
    roles.insert("accent".to_string(), colors.accent);
    roles.insert("accent-bg".to_string(), colors.accent_bg);
    roles.insert("selection".to_string(), colors.selection);
    roles.insert("text".to_string(), colors.text);
    roles.insert("text-dim".to_string(), colors.text_dim);
    roles.insert("text-muted".to_string(), colors.text_muted);
    roles.insert("prompt-bg".to_string(), colors.prompt_bg);
    roles.insert("running-bg".to_string(), colors.running_bg);
    roles.insert("success-bg".to_string(), colors.success_bg);
    roles.insert("warning-bg".to_string(), colors.warning_bg);
    roles.insert("error-bg".to_string(), colors.error_bg);
    roles.insert("diff-add-bg".to_string(), colors.diff_add_bg);
    roles.insert("diff-add-emph-bg".to_string(), colors.diff_add_emph_bg);
    roles.insert("diff-del-bg".to_string(), colors.diff_del_bg);
    roles.insert("diff-del-emph-bg".to_string(), colors.diff_del_emph_bg);
    roles.insert("success".to_string(), colors.success);
    roles.insert("warning".to_string(), colors.warning);
    roles.insert("error".to_string(), colors.error);
    roles.insert("code-keyword".to_string(), colors.code_keyword);
    roles.insert("code-string".to_string(), colors.code_string);
    roles.insert("code-type".to_string(), colors.code_type);
    roles.insert("code-function".to_string(), colors.code_function);
    roles
}

/// One config source's `themes` section, with the display label used in
/// same-level conflict warnings.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThemeSource {
    /// Display label: `shuvarie.kdl`, `.shuvarie/config.kdl`, `config.kdl`,
    /// or `themes.d/<file>`.
    pub label: String,

    pub themes: ThemesConfig,

    /// Whether the source belongs to the workspace (local) level; `false` is
    /// the global config's layer. Levels decide override order and same-level
    /// conflicts, so the flag is recorded at load time — deriving it from the
    /// chain position would misclassify a local layer as the global one when
    /// the global config file does not exist.
    pub local: bool,
}

/// The runtime theme set [`Config::load_themes`] builds: the merged theme
/// config plus one warning per same-level conflict (a definition defined by
/// more than one source of the same level loads neither copy).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThemeSet {
    pub themes: ThemesConfig,

    pub warnings: Vec<String>,
}

/// The palette a run paints with plus the warnings collected while resolving
/// it: same-level conflicts from [`ThemeSet`], and one warning when `ui.theme`
/// names a theme nothing defines.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTheme {
    pub colors: ThemeColors,

    pub warnings: Vec<String>,
}

impl ResolvedTheme {
    /// The built-in Faerun palette, no warnings.
    pub fn faerun() -> Self {
        Self {
            colors: ThemeColors::faerun(),
            warnings: Vec::new(),
        }
    }
}

impl ThemeSet {
    /// Resolves the palette for the run: `pref` (`ui.theme`) selects a theme
    /// as `name` or `name:variant`. The exact string names a theme first, so
    /// names containing `:` keep working; otherwise the last `:` separates an
    /// explicit variant. With no explicit variant the theme's definitions are
    /// picked by `detected` (the terminal background's mode): definitions
    /// whose `mode` match win — the base definition first, then alphabetical
    /// variants — and with no match the base definition, else the first
    /// remaining one, is used so a defined theme still wins over the
    /// built-in. Built-in themes (Faerun, Tokyo Night, Kanagawa, Ayu, One,
    /// Sha-Chi) resolve against their built-in palettes; user definitions
    /// shadow built-ins per name and variant. Unknown names and unknown
    /// explicit variants warn and fall back to the built-in Faerun.
    pub fn resolve(&self, pref: Option<&str>, detected: ThemeVariant) -> ResolvedTheme {
        let mut colors = builtin_colors(detected);
        let mut warnings = self.warnings.clone();
        if let Some(pref) = pref {
            let (name, variant) = self.split_pref(pref);
            let defs = self.candidates(&name);
            if defs.is_empty() {
                warnings.push(format!(
                    "theme `{pref}` is not defined by `themes {{ … }}`, a `themes.d` drop-in, or the built-in themes; using the built-in Faerun theme"
                ));
            } else if let Some(variant) = variant {
                match defs
                    .iter()
                    .find(|def| def.variant.as_deref() == Some(variant.as_str()))
                {
                    Some(def) => colors.apply(&def.colors),
                    None => warnings.push(format!(
                        "theme `{pref}` has no `{variant}` variant defined by `themes {{ … }}` or a `themes.d` drop-in; using the built-in Faerun theme"
                    )),
                }
            } else {
                colors.apply(&pick_by_mode(&defs, detected).colors);
            }
        }
        ResolvedTheme { colors, warnings }
    }

    /// Splits `ui.theme` into a theme name and an optional explicit variant:
    /// the exact whole string names a defined theme first (so names
    /// containing `:` keep working), otherwise the last `:` separates a
    /// variant.
    fn split_pref(&self, pref: &str) -> (String, Option<String>) {
        if !self.candidates(pref).is_empty() {
            return (pref.to_string(), None);
        }
        match pref.rsplit_once(':') {
            Some((name, variant)) if !name.is_empty() && !variant.is_empty() => {
                (name.to_string(), Some(variant.to_string()))
            }
            _ => (pref.to_string(), None),
        }
    }

    /// Every definition of the theme with the given name: the merged user
    /// definitions plus the unshadowed built-ins of every built-in family
    /// with that name (Faerun, Tokyo Night, Kanagawa, Ayu, One, Sha-Chi), base
    /// definition first, then alphabetical variants.
    fn candidates(&self, name: &str) -> Vec<ThemeDef> {
        let mut defs: Vec<ThemeDef> = self
            .themes
            .themes
            .iter()
            .filter(|(key, _)| key.0 == name)
            .map(|(_, def)| def.clone())
            .collect();
        for (builtin_name, builtin) in ThemeDef::builtins() {
            if builtin_name == name {
                let key = (name.to_string(), builtin.variant.clone());
                if !self.themes.themes.contains_key(&key) {
                    defs.push(builtin);
                }
            }
        }
        defs
    }

    /// Every selectable theme for the picker: the unset default leads as the
    /// Faerun row (the built-in Faerun palette by the detected terminal mode),
    /// then the built-in themes in family order — each family's own row
    /// resolving by mode, then one row per explicit variant (Faerun's own
    /// dark and light rows included) — then the user-defined themes
    /// alphabetically, base definition first, then variants. User
    /// definitions shadow built-ins per name and variant, through [`Self::resolve`].
    pub fn choices(&self, detected: ThemeVariant) -> Vec<ThemeChoice> {
        // The unset default leads, labelled as the Faerun family: it is the
        // palette by the detected terminal mode, exactly what the other
        // families' own rows do, so it doubles as Faerun's family row.
        let mut choices = vec![ThemeChoice {
            pref: None,
            label: "Faerun".to_string(),
            variant: None,
            colors: builtin_colors(detected),
        }];
        let builtins = ThemeDef::builtins();
        // Built-in rows: each family's own (mode-detected) row, then one row
        // per explicit variant definition. Faerun has no family row beyond
        // the auto row (a user-defined Faerun base shows up below instead).
        let mut family_seen: Vec<&'static str> = Vec::new();
        for (name, def) in &builtins {
            if *name != "Faerun" && !family_seen.contains(name) {
                family_seen.push(name);
                choices.push(ThemeChoice {
                    pref: Some((*name).to_string()),
                    label: (*name).to_string(),
                    variant: None,
                    colors: self.resolve(Some(name), detected).colors,
                });
            }
            if let Some(variant) = &def.variant {
                let pref = format!("{name}:{variant}");
                choices.push(ThemeChoice {
                    pref: Some(pref.clone()),
                    label: (*name).to_string(),
                    variant: Some(variant.clone()),
                    colors: self.resolve(Some(&pref), detected).colors,
                });
            }
        }
        // User-defined rows, alphabetical by name with the base definition
        // first (the key order), skipping definitions that shadow a built-in
        // (the built-in row resolves to their colors already).
        for key in self.themes.themes.keys() {
            if builtins
                .iter()
                .any(|(name, def)| *name == key.0 && def.variant == key.1)
            {
                continue;
            }
            let pref = match &key.1 {
                Some(variant) => format!("{}:{}", key.0, variant),
                None => key.0.clone(),
            };
            choices.push(ThemeChoice {
                colors: self.resolve(Some(&pref), detected).colors,
                pref: Some(pref),
                label: key.0.clone(),
                variant: key.1.clone(),
            });
        }
        choices
    }
}

/// One selectable row for the theme picker: the `ui.theme` value it writes
/// (`None` = the unset default), its display label, the explicit variant it
/// paints when one is, and the resolved palette for the run's detected mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeChoice {
    pub pref: Option<String>,
    pub label: String,
    pub variant: Option<String>,
    pub colors: ThemeColors,
}

/// The built-in Faerun palette for the detected terminal mode.
fn builtin_colors(detected: ThemeVariant) -> ThemeColors {
    match detected {
        ThemeVariant::Dark => ThemeColors::faerun(),
        ThemeVariant::Light => ThemeColors::faerun_light(),
    }
}

/// Picks the definition painting for the detected terminal mode:
/// definitions whose `mode` match win — base first, then alphabetical
/// variants (the candidate order) — and with no match the base definition
/// if present, else the first remaining one, keeps the theme alive.
fn pick_by_mode(defs: &[ThemeDef], detected: ThemeVariant) -> &ThemeDef {
    defs.iter()
        .find(|def| def.mode == detected)
        .unwrap_or(&defs[0])
}

#[cfg(test)]
mod tests;
