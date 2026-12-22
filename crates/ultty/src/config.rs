//! Configuration system for Ultty terminal emulator.
//!
//! Configuration is loaded from `~/.config/ultty/config.toml` if it exists,
//! otherwise sensible defaults are used.

use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use tracing::warn;

/// Default patched monospace font used for terminal icons.
pub const DEFAULT_FONT_FAMILY: &str = "DroidSansMono Nerd Font";

/// Main configuration structure.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct Config {
    /// Color configuration
    pub colors: ColorConfig,
    /// Font configuration
    pub font: FontConfig,
    /// Keybinding configuration
    pub keybindings: KeybindingConfig,
    /// Behavior configuration
    pub behavior: BehaviorConfig,
    /// What programs in the terminal are told about it
    pub terminal: TerminalConfig,
    /// Launch profiles
    pub profiles: ProfilesConfig,
    /// Scrollback search
    pub search: crate::vim::search::SearchOptions,
    /// Inline images (sixel and Kitty graphics)
    pub images: ImagesConfig,
    /// Quick terminal (drop-down/toggled window, ADR 0028)
    pub quick_terminal: QuickTerminalConfig,
    /// The log file and filter
    pub log: LogConfig,
}

const CONFIG_SECTIONS: &[&str] = &[
    "colors",
    "font",
    "keybindings",
    "behavior",
    "terminal",
    "profiles",
    "search",
    "images",
    "quick_terminal",
    "log",
];

impl Config {
    /// Load configuration from the default config file location.
    ///
    /// Returns default config if no config file exists.
    pub fn load() -> Self {
        Self::config_path()
            .and_then(|path| Self::load_from_path(&path).ok())
            .unwrap_or_else(|| {
                let mut config = Self::default();
                let dir = Self::config_dir().map(|dir| dir.join("themes"));
                config.colors.resolve_themes(dir.as_deref(), None);
                config
            })
    }

    /// Load configuration from a specific path.
    pub fn load_from_path(path: &PathBuf) -> Result<Self, ConfigError> {
        let contents = std::fs::read_to_string(path).map_err(ConfigError::Io)?;
        let raw: toml::Table = toml::from_str(&contents).map_err(ConfigError::Parse)?;
        let user_themes = path.parent().map(|dir| dir.join("themes"));
        Self::from_table(raw, user_themes.as_deref())
    }

    /// Load configuration from `config_path` (or the default config path when `None`),
    /// then apply repeatable CLI `-o KEY=VALUE` overrides in order.
    ///
    /// When `config_path` is `Some`, a missing or unreadable file or invalid TOML is
    /// returned as an error instead of falling back to defaults.
    pub fn load_with_options(
        config_path: Option<&std::path::Path>,
        overrides: &[String],
    ) -> Result<Self, ConfigError> {
        let (mut raw, user_themes) = match config_path {
            Some(path) => {
                let contents = std::fs::read_to_string(path).map_err(ConfigError::Io)?;
                let table: toml::Table = toml::from_str(&contents).map_err(ConfigError::Parse)?;
                let themes = path.parent().map(|dir| dir.join("themes"));
                (table, themes)
            }
            None => {
                let table = match Self::config_path() {
                    Some(path) if path.exists() => match std::fs::read_to_string(&path) {
                        Ok(contents) => match toml::from_str::<toml::Table>(&contents) {
                            Ok(table) => table,
                            Err(err) => {
                                warn!("Failed to parse {}: {err}; using defaults", path.display());
                                toml::Table::new()
                            }
                        },
                        Err(err) => {
                            warn!("Failed to read {}: {err}; using defaults", path.display());
                            toml::Table::new()
                        }
                    },
                    _ => toml::Table::new(),
                };
                let themes = Self::config_dir().map(|dir| dir.join("themes"));
                (table, themes)
            }
        };

        for spec in overrides {
            apply_override(&mut raw, spec)?;
        }

        Self::from_table(raw, user_themes.as_deref())
    }

    /// Load the configuration again for an app that is already running.
    ///
    /// Unlike [`Config::load_with_options`], a default config file that
    /// cannot be read or parsed is an error, so the caller keeps what it
    /// has: falling back to the defaults would undo the user's settings and
    /// drop scrollback past the default limit. A file that does not exist
    /// still gives the defaults.
    pub fn reload(
        config_path: Option<&std::path::Path>,
        overrides: &[String],
    ) -> Result<Self, ConfigError> {
        Self::reload_from(config_path, Self::config_path(), overrides)
    }

    fn reload_from(
        config_path: Option<&std::path::Path>,
        default_path: Option<PathBuf>,
        overrides: &[String],
    ) -> Result<Self, ConfigError> {
        let default_path = default_path.filter(|path| path.exists());
        Self::load_with_options(config_path.or(default_path.as_deref()), overrides)
    }

    fn from_table(
        raw: toml::Table,
        user_themes: Option<&std::path::Path>,
    ) -> Result<Self, ConfigError> {
        let mut config: Self = toml::Value::Table(raw.clone())
            .try_into()
            .map_err(ConfigError::Parse)?;
        config.colors.resolve_themes(
            user_themes,
            raw.get("colors").and_then(toml::Value::as_table),
        );
        config.warn_on_duplicate_keybindings();
        if config.font.metrics == FontMetricsMode::Legacy
            && raw
                .get("font")
                .and_then(toml::Value::as_table)
                .is_some_and(|font| !font.contains_key("size"))
        {
            config.font.size = 14.0;
        }
        config.font.clamp_size();
        config.font.clamp_line_height();
        config.behavior.clamp_scrollback();
        config.terminal.validate_term();
        Ok(config)
    }

    /// Get the default config file path.
    pub fn config_path() -> Option<PathBuf> {
        dirs::config_dir().map(|p| p.join("ultty").join("config.toml"))
    }

    /// Get the config directory path.
    pub fn config_dir() -> Option<PathBuf> {
        dirs::config_dir().map(|p| p.join("ultty"))
    }

    fn warn_on_duplicate_keybindings(&self) {
        let duplicates = self.keybindings.duplicate_bindings();
        for (binding, actions) in duplicates {
            warn!(
                "Duplicate keybinding '{}' assigned to actions: {}",
                binding,
                actions.join(", ")
            );
        }
    }
}

/// Color configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ColorConfig {
    /// Default foreground color
    #[serde(deserialize_with = "deserialize_color")]
    pub foreground: RgbColor,
    /// Default background color
    #[serde(deserialize_with = "deserialize_color")]
    pub background: RgbColor,
    /// Cursor color
    #[serde(deserialize_with = "deserialize_color")]
    pub cursor: RgbColor,
    /// Selection background color
    #[serde(deserialize_with = "deserialize_color_with_alpha")]
    pub selection: RgbaColor,
    /// Text colour inside a selection. Unset, each selected cell keeps its
    /// own colour while it is readable on the selection and otherwise takes
    /// the foreground or background colour that is.
    #[serde(deserialize_with = "deserialize_optional_color")]
    pub selection_foreground: Option<RgbColor>,
    /// 16-color palette
    pub palette: PaletteConfig,
    /// Named color themes (can be cycled with keybinding)
    #[serde(default)]
    pub themes: HashMap<String, ThemeConfig>,
    /// Currently active theme name (if using themes)
    pub theme: Option<String>,
}

/// A named color theme.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    /// Theme display name
    pub name: String,
    #[serde(deserialize_with = "deserialize_color")]
    pub foreground: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub background: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub cursor: RgbColor,
    #[serde(deserialize_with = "deserialize_color_with_alpha")]
    pub selection: RgbaColor,
    /// See [`ColorConfig::selection_foreground`].
    #[serde(deserialize_with = "deserialize_optional_color")]
    pub selection_foreground: Option<RgbColor>,
    pub palette: Option<PaletteConfig>,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            foreground: RgbColor::new(0xF5, 0xF5, 0xF5),
            background: RgbColor::new(0x1E, 0x1E, 0x1E),
            cursor: RgbColor::new(0xFF, 0xFF, 0xFF),
            selection: RgbaColor::new(0x4D, 0x4D, 0x4D, 0x80),
            selection_foreground: None,
            palette: None,
        }
    }
}

impl ThemeConfig {
    /// Create a light theme.
    pub fn light() -> Self {
        Self {
            name: "Light".to_string(),
            foreground: RgbColor::new(0x00, 0x00, 0x00),
            background: RgbColor::new(0xFF, 0xFF, 0xFF),
            cursor: RgbColor::new(0x00, 0x00, 0x00),
            selection: RgbaColor::new(0xA6, 0xCB, 0xE8, 0xFF),
            selection_foreground: None,
            palette: Some(PaletteConfig::light()),
        }
    }

    /// Create a dark theme.
    pub fn dark() -> Self {
        Self {
            name: "Dark".to_string(),
            foreground: RgbColor::new(0xF5, 0xF5, 0xF5),
            background: RgbColor::new(0x1E, 0x1E, 0x1E),
            cursor: RgbColor::new(0xFF, 0xFF, 0xFF),
            selection: RgbaColor::new(0x4D, 0x4D, 0x4D, 0x80),
            selection_foreground: None,
            palette: None,
        }
    }

    /// Create the Gruvbox Dark theme (hard contrast) - classic dark theme.
    pub fn gruvbox_dark() -> Self {
        Self {
            name: "Gruvbox Dark".to_string(),
            foreground: RgbColor::new(0xEB, 0xDB, 0xB2), // fg
            background: RgbColor::new(0x1D, 0x20, 0x21), // bg0_h (hard) - darkest
            cursor: RgbColor::new(0xFE, 0x80, 0x19),     // orange cursor
            selection: RgbaColor::new(0x45, 0x85, 0x88, 0x80), // blue selection
            selection_foreground: None,
            palette: Some(PaletteConfig::gruvbox_dark()),
        }
    }

    /// Create the Tokyo Night theme - very dark, cool tones.
    pub fn tokyo_night() -> Self {
        Self {
            name: "Tokyo Night".to_string(),
            foreground: RgbColor::new(0xA9, 0xB1, 0xD6), // fg
            background: RgbColor::new(0x1A, 0x1B, 0x26), // bg - very dark
            cursor: RgbColor::new(0x7A, 0xA2, 0xF7),     // blue cursor
            selection: RgbaColor::new(0x33, 0x46, 0x7C, 0xFF), // tokyonight bg_visual, brightened
            selection_foreground: None,
            palette: Some(PaletteConfig::tokyo_night()),
        }
    }

    /// Create the Catppuccin Mocha theme - modern dark theme.
    pub fn catppuccin_mocha() -> Self {
        Self {
            name: "Catppuccin Mocha".to_string(),
            foreground: RgbColor::new(0xCD, 0xD6, 0xF4), // text
            background: RgbColor::new(0x1E, 0x1E, 0x2E), // base
            cursor: RgbColor::new(0xF5, 0xE0, 0xDC),     // rosewater cursor
            selection: RgbaColor::new(0x45, 0x47, 0x5A, 0xC0), // surface1
            selection_foreground: None,
            palette: Some(PaletteConfig::catppuccin_mocha()),
        }
    }

    /// Create the Everforest Dark theme - comfortable green-based dark theme.
    pub fn everforest_dark() -> Self {
        Self {
            name: "Everforest Dark".to_string(),
            foreground: RgbColor::new(0xF2, 0xE8, 0xD5), // fg (brightened)
            background: RgbColor::new(0x2D, 0x35, 0x3B), // bg0 (medium)
            cursor: RgbColor::new(0xA7, 0xC0, 0x80),     // green cursor
            selection: RgbaColor::new(0x4A, 0x5F, 0x6B, 0xFF), // blue-grey, 1.9:1 on the background
            selection_foreground: None,
            palette: Some(PaletteConfig::everforest_dark()),
        }
    }
}

impl Default for ColorConfig {
    fn default() -> Self {
        let themes = crate::themes::default_registry();

        let default_theme = ThemeConfig::everforest_dark();

        Self {
            foreground: default_theme.foreground,
            background: default_theme.background,
            cursor: default_theme.cursor,
            selection: default_theme.selection,
            selection_foreground: default_theme.selection_foreground,
            palette: PaletteConfig::everforest_dark(),
            themes,
            theme: Some("everforest-dark".to_string()),
        }
    }
}

impl ColorConfig {
    /// Get the available theme names, sorted.
    pub fn theme_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.themes.keys().cloned().collect();
        names.sort();
        names
    }

    /// Get a theme by name. Names match without regard to case, and a space
    /// or underscore is the same as a dash.
    pub fn get_theme(&self, name: &str) -> Option<&ThemeConfig> {
        self.themes.get(&crate::themes::normalize_name(name))
    }

    /// Complete the theme registry after the config file is read: the
    /// built-in and bundled themes, then the user's `themes/` directory,
    /// then `[colors.themes.*]` tables from the config file itself, each
    /// replacing earlier themes of the same name. When the file names a
    /// `theme`, that theme sets the colours, and any colour the file also
    /// sets explicitly wins over it. `raw` is the file's `[colors]` table.
    pub(crate) fn resolve_themes(
        &mut self,
        user_dir: Option<&std::path::Path>,
        raw: Option<&toml::Table>,
    ) {
        let inline = if raw.is_some_and(|t| t.contains_key("themes")) {
            std::mem::take(&mut self.themes)
        } else {
            HashMap::new()
        };
        let mut registry = crate::themes::default_registry();
        if let Some(dir) = user_dir {
            registry.extend(crate::themes::load_dir(dir));
        }
        registry.extend(
            inline
                .into_iter()
                .map(|(key, theme)| (crate::themes::normalize_name(&key), theme)),
        );
        self.themes = registry;

        let Some(raw) = raw else { return };
        let Some(name) = raw.get("theme").and_then(toml::Value::as_str) else {
            return;
        };
        let Some(theme) = self.get_theme(name).cloned() else {
            warn!("theme '{name}' not found; run `ultty --list-themes`");
            return;
        };
        let mut base = ColorConfig {
            palette: PaletteConfig::default(),
            ..ColorConfig::default()
        };
        base.apply_theme(&theme);
        if raw.contains_key("foreground") {
            base.foreground = self.foreground;
        }
        if raw.contains_key("background") {
            base.background = self.background;
        }
        if raw.contains_key("cursor") {
            base.cursor = self.cursor;
        }
        if raw.contains_key("selection") {
            base.selection = self.selection;
        }
        if raw.contains_key("selection_foreground") {
            base.selection_foreground = self.selection_foreground;
        }
        if let Some(palette) = raw.get("palette").and_then(toml::Value::as_table) {
            let mut colors = base.palette.to_array();
            let explicit = self.palette.to_array();
            for (i, key) in crate::themes::palette_keys().iter().enumerate() {
                if palette.contains_key(*key) {
                    colors[i] = explicit[i];
                }
            }
            base.palette = crate::themes::palette_from_array(colors);
        }
        base.themes = std::mem::take(&mut self.themes);
        base.theme = Some(crate::themes::normalize_name(name));
        *self = base;
    }

    /// Apply a theme to this color config.
    pub fn apply_theme(&mut self, theme: &ThemeConfig) {
        self.foreground = theme.foreground;
        self.background = theme.background;
        self.cursor = theme.cursor;
        self.selection = theme.selection;
        self.selection_foreground = theme.selection_foreground;
        if let Some(ref palette) = theme.palette {
            self.palette = palette.clone();
        }
    }

    /// The colours terminals report to applications that ask (OSC 4, 10,
    /// 11, 12): the ones they are drawn with.
    pub fn theme_colors(&self) -> crate::grid::ThemeColors {
        let rgb = |c: RgbColor| [c.r, c.g, c.b];
        crate::grid::ThemeColors {
            foreground: rgb(self.foreground),
            background: rgb(self.background),
            cursor: rgb(self.cursor),
            ansi: self.palette.to_array().map(rgb),
        }
    }
}

/// 16-color palette configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PaletteConfig {
    #[serde(deserialize_with = "deserialize_color")]
    pub black: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub red: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub green: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub yellow: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub blue: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub magenta: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub cyan: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub white: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub bright_black: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub bright_red: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub bright_green: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub bright_yellow: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub bright_blue: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub bright_magenta: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub bright_cyan: RgbColor,
    #[serde(deserialize_with = "deserialize_color")]
    pub bright_white: RgbColor,
}

impl Default for PaletteConfig {
    fn default() -> Self {
        Self {
            // Normal colors (matching ColorScheme::dark())
            black: RgbColor::new(0x00, 0x00, 0x00),
            red: RgbColor::new(0xCD, 0x00, 0x00),
            green: RgbColor::new(0x00, 0xCD, 0x00),
            yellow: RgbColor::new(0xCD, 0xCD, 0x00),
            blue: RgbColor::new(0x00, 0x00, 0xEE),
            magenta: RgbColor::new(0xCD, 0x00, 0xCD),
            cyan: RgbColor::new(0x00, 0xCD, 0xCD),
            white: RgbColor::new(0xF5, 0xF5, 0xF5),
            // Bright colors
            bright_black: RgbColor::new(0x7F, 0x7F, 0x7F),
            bright_red: RgbColor::new(0xFF, 0x00, 0x00),
            bright_green: RgbColor::new(0x00, 0xFF, 0x00),
            bright_yellow: RgbColor::new(0xFF, 0xFF, 0x00),
            bright_blue: RgbColor::new(0x5C, 0x5C, 0xFF),
            bright_magenta: RgbColor::new(0xFF, 0x00, 0xFF),
            bright_cyan: RgbColor::new(0x00, 0xFF, 0xFF),
            bright_white: RgbColor::new(0xFF, 0xFF, 0xFF),
        }
    }
}

impl PaletteConfig {
    /// Get the 16 colors as an array.
    pub fn to_array(&self) -> [RgbColor; 16] {
        [
            self.black,
            self.red,
            self.green,
            self.yellow,
            self.blue,
            self.magenta,
            self.cyan,
            self.white,
            self.bright_black,
            self.bright_red,
            self.bright_green,
            self.bright_yellow,
            self.bright_blue,
            self.bright_magenta,
            self.bright_cyan,
            self.bright_white,
        ]
    }

    /// Create a light-themed palette.
    pub fn light() -> Self {
        Self {
            // Light theme uses darker colors for contrast on white background
            black: RgbColor::new(0x00, 0x00, 0x00),
            red: RgbColor::new(0xC9, 0x1B, 0x00),
            green: RgbColor::new(0x00, 0xC2, 0x00),
            yellow: RgbColor::new(0xC7, 0xC4, 0x00),
            blue: RgbColor::new(0x00, 0x00, 0xDB),
            magenta: RgbColor::new(0xC9, 0x30, 0xC7),
            cyan: RgbColor::new(0x00, 0xC5, 0xC7),
            white: RgbColor::new(0xC7, 0xC7, 0xC7),
            // Bright colors
            bright_black: RgbColor::new(0x67, 0x67, 0x67),
            bright_red: RgbColor::new(0xFF, 0x6D, 0x67),
            bright_green: RgbColor::new(0x5F, 0xF9, 0x67),
            bright_yellow: RgbColor::new(0xFE, 0xFB, 0x67),
            bright_blue: RgbColor::new(0x68, 0x71, 0xFF),
            bright_magenta: RgbColor::new(0xFF, 0x76, 0xFF),
            bright_cyan: RgbColor::new(0x5F, 0xFD, 0xFF),
            bright_white: RgbColor::new(0xFF, 0xFF, 0xFF),
        }
    }

    /// Create Gruvbox Dark palette (hard contrast).
    pub fn gruvbox_dark() -> Self {
        Self {
            // Gruvbox dark colors - classic warm dark theme
            black: RgbColor::new(0x28, 0x28, 0x28),   // bg
            red: RgbColor::new(0xCC, 0x24, 0x1D),     // red
            green: RgbColor::new(0x98, 0x97, 0x1A),   // green
            yellow: RgbColor::new(0xD7, 0x99, 0x21),  // yellow
            blue: RgbColor::new(0x45, 0x85, 0x88),    // blue
            magenta: RgbColor::new(0xB1, 0x62, 0x86), // purple
            cyan: RgbColor::new(0x68, 0x9D, 0x6A),    // aqua
            white: RgbColor::new(0xA8, 0x99, 0x84),   // fg4
            // Bright colors
            bright_black: RgbColor::new(0x92, 0x83, 0x74), // gray
            bright_red: RgbColor::new(0xFB, 0x49, 0x34),   // bright red
            bright_green: RgbColor::new(0xB8, 0xBB, 0x26), // bright green
            bright_yellow: RgbColor::new(0xFA, 0xBD, 0x2F), // bright yellow
            bright_blue: RgbColor::new(0x83, 0xA5, 0x98),  // bright blue
            bright_magenta: RgbColor::new(0xD3, 0x86, 0x9B), // bright purple
            bright_cyan: RgbColor::new(0x8E, 0xC0, 0x7C),  // bright aqua
            bright_white: RgbColor::new(0xEB, 0xDB, 0xB2), // fg
        }
    }

    /// Create Tokyo Night palette - very dark, cool tones.
    pub fn tokyo_night() -> Self {
        Self {
            // Tokyo Night colors - modern dark theme
            black: RgbColor::new(0x32, 0x34, 0x4A), // terminal black
            red: RgbColor::new(0xF7, 0x76, 0x8E),   // red
            green: RgbColor::new(0x9E, 0xCE, 0x6A), // green
            yellow: RgbColor::new(0xE0, 0xAF, 0x68), // yellow
            blue: RgbColor::new(0x7A, 0xA2, 0xF7),  // blue
            magenta: RgbColor::new(0xAD, 0x8E, 0xE6), // magenta
            cyan: RgbColor::new(0x44, 0x9D, 0xAB),  // cyan
            white: RgbColor::new(0x78, 0x7C, 0x99), // fg_dark
            // Bright colors
            bright_black: RgbColor::new(0x44, 0x4B, 0x6A), // comment
            bright_red: RgbColor::new(0xFF, 0x7A, 0x93),   // bright red
            bright_green: RgbColor::new(0xB9, 0xF2, 0x7C), // bright green
            bright_yellow: RgbColor::new(0xFF, 0x9E, 0x64), // orange
            bright_blue: RgbColor::new(0x7D, 0xA6, 0xFF),  // bright blue
            bright_magenta: RgbColor::new(0xBB, 0x9A, 0xF7), // bright magenta
            bright_cyan: RgbColor::new(0x0D, 0xB9, 0xD7),  // bright cyan
            bright_white: RgbColor::new(0xAC, 0xB0, 0xD0), // fg
        }
    }

    /// Create Catppuccin Mocha palette - modern dark theme.
    pub fn catppuccin_mocha() -> Self {
        Self {
            // Catppuccin Mocha colors
            black: RgbColor::new(0x45, 0x47, 0x5A), // surface1
            red: RgbColor::new(0xF3, 0x8B, 0xA8),   // red
            green: RgbColor::new(0xA6, 0xE3, 0xA1), // green
            yellow: RgbColor::new(0xF9, 0xE2, 0xAF), // yellow
            blue: RgbColor::new(0x89, 0xB4, 0xFA),  // blue
            magenta: RgbColor::new(0xF5, 0xC2, 0xE7), // pink
            cyan: RgbColor::new(0x94, 0xE2, 0xD5),  // teal
            white: RgbColor::new(0xBA, 0xC2, 0xDE), // subtext1
            // Bright colors
            bright_black: RgbColor::new(0x58, 0x5B, 0x70), // surface2
            bright_red: RgbColor::new(0xF3, 0x8B, 0xA8),   // red
            bright_green: RgbColor::new(0xA6, 0xE3, 0xA1), // green
            bright_yellow: RgbColor::new(0xF9, 0xE2, 0xAF), // yellow
            bright_blue: RgbColor::new(0x89, 0xB4, 0xFA),  // blue
            bright_magenta: RgbColor::new(0xF5, 0xC2, 0xE7), // pink
            bright_cyan: RgbColor::new(0x94, 0xE2, 0xD5),  // teal
            bright_white: RgbColor::new(0xA6, 0xAD, 0xC8), // subtext0
        }
    }

    /// Create Everforest Dark palette - comfortable green-based theme.
    pub fn everforest_dark() -> Self {
        Self {
            // Everforest Dark colors
            black: RgbColor::new(0x4B, 0x56, 0x5C),   // bg3
            red: RgbColor::new(0xE6, 0x7E, 0x80),     // red
            green: RgbColor::new(0xA7, 0xC0, 0x80),   // green
            yellow: RgbColor::new(0xDB, 0xBC, 0x7F),  // yellow
            blue: RgbColor::new(0x7F, 0xBB, 0xB3),    // blue
            magenta: RgbColor::new(0xD6, 0x99, 0xB6), // purple
            cyan: RgbColor::new(0x83, 0xC0, 0x92),    // aqua
            white: RgbColor::new(0xE8, 0xDC, 0xC4),   // fg (brightened)
            // Bright colors
            bright_black: RgbColor::new(0x9D, 0xA9, 0xA0), // grey1 (5.1:1 contrast)
            bright_red: RgbColor::new(0xE6, 0x7E, 0x80),   // red
            bright_green: RgbColor::new(0xA7, 0xC0, 0x80), // green
            bright_yellow: RgbColor::new(0xE6, 0x98, 0x75), // orange
            bright_blue: RgbColor::new(0x7F, 0xBB, 0xB3),  // blue
            bright_magenta: RgbColor::new(0xD6, 0x99, 0xB6), // purple
            bright_cyan: RgbColor::new(0x83, 0xC0, 0x92),  // aqua
            bright_white: RgbColor::new(0xF2, 0xE8, 0xD5), // fg (brightened)
        }
    }
}

/// Units and line-height basis used to size terminal cells.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontMetricsMode {
    /// Typographic points and the font's natural line height.
    #[default]
    Points,
    /// Logical pixels and the font size as the line-height basis.
    Legacy,
}

impl FontMetricsMode {
    /// Suffix for the configured size before the display scale is applied.
    pub fn size_unit(self) -> &'static str {
        match self {
            Self::Points => "pt",
            Self::Legacy => "px",
        }
    }
}

/// Font configuration.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct FontConfig {
    /// Font family name
    pub family: String,
    /// Family for bold text. Empty (the default) uses `family`'s own bold
    /// face, or a synthesized bold when it has none.
    pub bold_family: String,
    /// Family for italic text. Empty uses `family`'s italic face, or a
    /// skewed regular face when it has none.
    pub italic_family: String,
    /// Family for bold italic text. Empty uses `family`, as for
    /// `bold_family` and `italic_family`; it does not fall back to either.
    pub bold_italic_family: String,
    /// OpenType features applied when shaping, in order: `"calt"` or
    /// `"+calt"` turns one on, `"-liga"` turns it off, `"ss01=2"` sets a
    /// value. A later entry for the same feature wins. Entries that do not
    /// parse are ignored with a warning (see [`parse_font_features`]).
    pub features: Vec<String>,
    /// Draw ranges of codepoints from a specific family, as a list of
    /// `{ range = "U+E0A0-U+E0A3", family = "Symbols Nerd Font Mono" }`
    /// tables. A later entry wins where ranges overlap. See
    /// [`parse_codepoint_map`].
    pub codepoint_map: Vec<CodepointMapEntry>,
    /// Selects the units for size and the line-height basis.
    pub metrics: FontMetricsMode,
    /// Font size in the units selected by `metrics`, before display scaling.
    pub size: f32,
    /// Multiplier on the line-height basis selected by `metrics`.
    /// Cell height rounds up to whole pixels. The multiplier is clamped to
    /// [`MIN_LINE_HEIGHT`]..=[`MAX_LINE_HEIGHT`].
    pub line_height: f32,
    /// Draw font ligatures (`=>`, `!=`, `===` in fonts such as Fira Code).
    ///
    /// This is a switch over joining cells, not over `features`: when off,
    /// no cells are shaped together, so `calt` and `liga` cannot join
    /// neighbours whatever `features` says; the other features still apply
    /// to each cell.
    ///
    /// When on, runs of printable ASCII cells that contain punctuation and
    /// share a face and foreground color are shaped together, so the font
    /// can join them. A run ends at the block cursor, so the cursor's cell
    /// is always drawn on its own. When off, each cell is shaped alone.
    /// Single cells and multi-codepoint graphemes always get full shaping
    /// (with font fallback) either way.
    pub ligatures: bool,
    /// Color emoji font family for emoji-presentation characters (`😀`,
    /// `❤️`). Empty (the default) picks the first installed of Noto Color
    /// Emoji, Apple Color Emoji, Segoe UI Emoji, Twemoji, Twitter Color
    /// Emoji, JoyPixels and OpenMoji Color.
    pub emoji: String,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            // A patched monospace default keeps terminal UI icons readable in
            // apps such as LazyVim. Users can override this in config.toml.
            family: DEFAULT_FONT_FAMILY.to_string(),
            bold_family: String::new(),
            italic_family: String::new(),
            bold_italic_family: String::new(),
            features: Vec::new(),
            codepoint_map: Vec::new(),
            metrics: FontMetricsMode::Points,
            size: 11.0,
            // 1.0 = no extra spacing between lines, required for block characters
            // to touch (e.g., OpenCode logo). Users can increase if they prefer
            // more line spacing for regular text.
            line_height: 1.0,
            ligatures: true,
            emoji: String::new(),
        }
    }
}

/// Smallest font size the renderer accepts in the selected units.
pub const MIN_FONT_SIZE: f32 = 4.0;

/// Largest font size the renderer accepts in the selected units.
pub const MAX_FONT_SIZE: f32 = 128.0;

impl FontConfig {
    /// Check if using the system monospace fallback.
    pub fn is_system_font(&self) -> bool {
        self.family.is_empty()
    }

    /// Clamp `size` into [`MIN_FONT_SIZE`]..=[`MAX_FONT_SIZE`], warning when
    /// the configured value was out of range or not a number.
    ///
    /// A zero, negative, NaN or huge size would give zero-width cells and
    /// nonsensical grid dimensions.
    pub fn clamp_size(&mut self) {
        let clamped = clamp_font_size(self.size);
        if clamped != self.size {
            warn!(
                "font.size {} is out of range; using {} (allowed {}..={})",
                self.size, clamped, MIN_FONT_SIZE, MAX_FONT_SIZE
            );
            self.size = clamped;
        }
    }
}

/// One entry of `font.codepoint_map`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CodepointMapEntry {
    /// `U+E0A0` or `U+E0A0-U+E0A3` (inclusive).
    pub range: String,
    /// The family to draw the range from.
    pub family: String,
}

/// Parse `U+XXXX` or `U+XXXX-U+YYYY` (hex, case-insensitive) into an
/// inclusive range of characters. `None` for anything else, including a
/// reversed range or a value that is not a Unicode scalar value.
pub fn parse_codepoint_range(range: &str) -> Option<std::ops::RangeInclusive<char>> {
    fn one(text: &str) -> Option<char> {
        let hex = text
            .trim()
            .strip_prefix("U+")
            .or_else(|| text.trim().strip_prefix("u+"))?;
        if hex.is_empty() || hex.len() > 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        char::from_u32(u32::from_str_radix(hex, 16).ok()?)
    }
    let (start, end) = match range.split_once('-') {
        Some((start, end)) => (one(start)?, one(end)?),
        None => {
            let ch = one(range)?;
            (ch, ch)
        }
    };
    (start <= end).then_some(start..=end)
}

/// The entries of `font.codepoint_map` as ranges with their families, in
/// order, warning about entries with a bad range or no family and skipping
/// them.
pub fn parse_codepoint_map(
    entries: &[CodepointMapEntry],
) -> Vec<(std::ops::RangeInclusive<char>, String)> {
    entries
        .iter()
        .filter_map(|entry| {
            let range = parse_codepoint_range(&entry.range);
            if range.is_none() || entry.family.is_empty() {
                warn!(
                    "font.codepoint_map entry {:?} -> {:?} needs a range such as \"U+E0A0-U+E0A3\" and a family; ignoring it",
                    entry.range, entry.family
                );
                return None;
            }
            range.map(|range| (range, entry.family.clone()))
        })
        .collect()
}

/// One OpenType feature setting from `font.features`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FontFeature {
    /// Four-byte feature tag, such as `*b"liga"`.
    pub tag: [u8; 4],
    /// 0 turns the feature off, 1 on; larger values pick an alternate in
    /// features that have several (`ss01=2`).
    pub value: u32,
}

impl FontFeature {
    /// Parse `calt`, `+calt`, `-liga` or `ss01=2`. Returns `None` for
    /// anything else: a tag must be four printable ASCII characters, and a
    /// value may follow only an unsigned or `+` tag.
    pub fn parse(entry: &str) -> Option<Self> {
        let entry = entry.trim();
        let (off, rest) = match entry.as_bytes().first()? {
            b'-' => (true, &entry[1..]),
            b'+' => (false, &entry[1..]),
            _ => (false, entry),
        };
        let (tag, value) = match rest.split_once('=') {
            Some((tag, value)) if !off => (tag, value.trim().parse::<u32>().ok()?),
            Some(_) => return None,
            None => (rest, u32::from(!off)),
        };
        let tag: [u8; 4] = tag.as_bytes().try_into().ok()?;
        tag.iter()
            .all(|b| b.is_ascii_graphic() || *b == b' ')
            .then_some(Self { tag, value })
    }
}

/// The settings in `font.features`, in order, warning about entries that do
/// not parse and skipping them.
pub fn parse_font_features(entries: &[String]) -> Vec<FontFeature> {
    entries
        .iter()
        .filter_map(|entry| {
            let feature = FontFeature::parse(entry);
            if feature.is_none() {
                warn!("font.features entry {entry:?} is not a feature (expected e.g. \"calt\", \"-liga\", \"ss01=2\"); ignoring it");
            }
            feature
        })
        .collect()
}

/// Smallest `font.line_height` accepted.
pub const MIN_LINE_HEIGHT: f32 = 0.5;

/// Largest `font.line_height` accepted.
pub const MAX_LINE_HEIGHT: f32 = 3.0;

impl FontConfig {
    /// Clamp `line_height` into [`MIN_LINE_HEIGHT`]..=[`MAX_LINE_HEIGHT`],
    /// warning when it was out of range or not a number. A zero or NaN
    /// multiplier would give one-pixel cells.
    pub fn clamp_line_height(&mut self) {
        let clamped = if self.line_height.is_nan() {
            FontConfig::default().line_height
        } else {
            self.line_height.clamp(MIN_LINE_HEIGHT, MAX_LINE_HEIGHT)
        };
        if clamped != self.line_height {
            warn!(
                "font.line_height {} is out of range; using {} (allowed {}..={})",
                self.line_height, clamped, MIN_LINE_HEIGHT, MAX_LINE_HEIGHT
            );
            self.line_height = clamped;
        }
    }
}

/// Clamp a font size into the supported range, mapping NaN to the default.
pub fn clamp_font_size(size: f32) -> f32 {
    if size.is_nan() {
        return FontConfig::default().size;
    }
    size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
}

/// Keybinding configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct KeybindingConfig {
    /// Copy selection to clipboard
    pub copy: String,
    /// Paste from clipboard
    pub paste: String,
    /// Create new tab
    pub new_tab: String,
    /// Close current tab
    pub close_tab: String,
    /// Next tab
    pub next_tab: String,
    /// Previous tab
    pub prev_tab: String,
    /// Split pane horizontally
    pub split_horizontal: String,
    /// Split pane vertically
    pub split_vertical: String,
    /// Focus pane to the left
    pub focus_pane_left: String,
    /// Focus pane to the right
    pub focus_pane_right: String,
    /// Focus pane above
    pub focus_pane_up: String,
    /// Focus pane below
    pub focus_pane_down: String,
    /// Close current pane
    pub close_pane: String,
    /// Enter vim/copy mode
    pub vim_mode: String,
    /// Search scrollback (find)
    pub find: String,
    /// Reload configuration
    pub reload_config: String,
    /// Show keyboard shortcuts overlay
    pub show_shortcuts: String,
    /// Show native protocol status overlay
    pub protocol_status: String,
    /// Open the command palette
    pub command_palette: String,
    /// Cycle through color themes
    pub cycle_theme: String,
    /// Increase font size
    pub font_increase: String,
    /// Decrease font size
    pub font_decrease: String,
    /// Reset font size to default
    pub font_reset: String,
    /// Take a screenshot of the terminal
    pub screenshot: String,
    /// Dump terminal state to file for debugging
    pub debug_dump: String,
    /// Scroll back through history by a page (main screen only; on the
    /// alternate screen the key goes to the app)
    pub scroll_page_up: String,
    /// Scroll forward through history by a page
    pub scroll_page_down: String,
    /// Scroll to the previous shell prompt (needs shell integration; main
    /// screen only)
    pub jump_prev_prompt: String,
    /// Scroll to the next shell prompt, or to the bottom after the last
    pub jump_next_prompt: String,
    /// Select the output of the last command, when it fits on screen
    pub select_last_output: String,
    /// Additional custom keybindings
    #[serde(flatten)]
    pub custom: HashMap<String, String>,
}

impl Default for KeybindingConfig {
    fn default() -> Self {
        Self {
            copy: "ctrl+shift+c".to_string(),
            paste: "ctrl+shift+v".to_string(),
            new_tab: "ctrl+shift+t".to_string(),
            close_tab: "ctrl+shift+w".to_string(),
            next_tab: "ctrl+tab".to_string(),
            prev_tab: "ctrl+shift+tab".to_string(),
            split_horizontal: "ctrl+shift+d".to_string(),
            split_vertical: "ctrl+shift+e".to_string(),
            focus_pane_left: "ctrl+shift+left".to_string(),
            focus_pane_right: "ctrl+shift+right".to_string(),
            focus_pane_up: "ctrl+shift+up".to_string(),
            focus_pane_down: "ctrl+shift+down".to_string(),
            close_pane: "ctrl+shift+x".to_string(),
            vim_mode: "ctrl+shift+space".to_string(),
            find: "ctrl+shift+f".to_string(),
            reload_config: "ctrl+shift+r".to_string(),
            show_shortcuts: "ctrl+shift+?".to_string(),
            protocol_status: "ctrl+shift+i".to_string(),
            command_palette: "ctrl+shift+p".to_string(),
            cycle_theme: "ctrl+shift+n".to_string(),
            font_increase: "ctrl+=".to_string(),
            font_decrease: "ctrl+-".to_string(),
            font_reset: "ctrl+0".to_string(),
            screenshot: "ctrl+shift+s".to_string(),
            debug_dump: "ctrl+shift+alt+d".to_string(),
            scroll_page_up: "shift+pageup".to_string(),
            scroll_page_down: "shift+pagedown".to_string(),
            jump_prev_prompt: "ctrl+shift+pageup".to_string(),
            jump_next_prompt: "ctrl+shift+pagedown".to_string(),
            select_last_output: "ctrl+shift+o".to_string(),
            custom: HashMap::new(),
        }
    }
}

impl KeybindingConfig {
    /// Return duplicate keybindings as (binding, actions) pairs.
    pub fn duplicate_bindings(&self) -> Vec<(String, Vec<String>)> {
        let mut by_binding: HashMap<String, Vec<String>> = HashMap::new();

        for (action, binding) in self.all_bindings() {
            let normalized = binding.trim().to_lowercase();
            if normalized.is_empty() {
                continue;
            }
            by_binding.entry(normalized).or_default().push(action);
        }

        let mut duplicates: Vec<(String, Vec<String>)> = by_binding
            .into_iter()
            .filter_map(|(binding, mut actions)| {
                if actions.len() > 1 {
                    actions.sort();
                    Some((binding, actions))
                } else {
                    None
                }
            })
            .collect();

        duplicates.sort_by(|a, b| a.0.cmp(&b.0));
        duplicates
    }

    fn all_bindings(&self) -> Vec<(String, String)> {
        let mut bindings: Vec<(String, String)> = crate::action::Action::ALL
            .iter()
            .map(|action| {
                (
                    action.config_key().to_string(),
                    action.binding(self).to_string(),
                )
            })
            .collect();

        let mut custom: Vec<(String, String)> = self
            .custom
            .iter()
            .map(|(action, binding)| (action.clone(), binding.clone()))
            .collect();
        custom.sort_by(|a, b| a.0.cmp(&b.0));
        bindings.extend(custom);
        bindings
    }

    /// Parse a keybinding string into modifiers and key.
    ///
    /// Format: `mod1+mod2+key` where modifiers are ctrl, shift, alt, super
    pub fn parse_keybinding(binding: &str) -> Option<ParsedKeybinding> {
        let lowercased = binding.to_lowercase();
        let parts: Vec<&str> = lowercased.split('+').collect();
        if parts.is_empty() {
            return None;
        }

        let mut ctrl = false;
        let mut shift = false;
        let mut alt = false;
        let mut super_key = false;
        let mut key = None;

        for (i, part) in parts.iter().enumerate() {
            let part = part.trim();
            if i == parts.len() - 1 {
                // Last part is the key
                key = Some(part.to_string());
            } else {
                // Modifier
                match part {
                    "ctrl" | "control" => ctrl = true,
                    "shift" => shift = true,
                    "alt" => alt = true,
                    "super" | "cmd" | "meta" | "win" => super_key = true,
                    _ => return None,
                }
            }
        }

        key.map(|k| ParsedKeybinding {
            ctrl,
            shift,
            alt,
            super_key,
            key: k,
        })
    }
}

/// A parsed keybinding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedKeybinding {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub super_key: bool,
    pub key: String,
}

/// Default extra characters treated as part of a word during double-click selection.
pub const DEFAULT_SELECTION_WORD_CHARS: &str = "_-.";

/// Behavior configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BehaviorConfig {
    /// Lines of scrollback each pane keeps, at most
    /// [`MAX_SCROLLBACK_LINES`]. A config reload applies it to open panes
    /// too; lowering it drops their oldest lines.
    pub scrollback_lines: usize,
    /// Enable URL detection
    pub url_detection: bool,
    /// Copy on selection (like xterm)
    pub copy_on_select: bool,
    /// Extra non-alphanumeric characters included in double-click word
    /// selection (default `"_-."`). Applies immediately on config reload.
    pub selection_word_chars: String,
    /// Enable visual bell (border flash)
    pub bell_visual: bool,
    /// Mark the window as wanting attention (the taskbar urgency hint) when
    /// a pane rings the bell while the window is unfocused. Ultty has no
    /// audible bell.
    pub bell_urgent: bool,
    /// Let the cursor blink when a program asks for a blinking cursor (the
    /// default shape blinks). When false the cursor is always steady. It
    /// blinks only in the focused window.
    pub cursor_blink: bool,
    /// Whether programs may set the clipboard with OSC 52.
    ///
    /// `"allow"` (the default) lets the focused pane write the clipboard;
    /// `"deny"` ignores every OSC 52 write. Any program whose output reaches
    /// the pane can write, including a `cat`ed file or a remote host over ssh.
    /// OSC 52 clipboard reads are always refused.
    pub clipboard_write: ClipboardWrite,
    /// Whether Ctrl+clicking a loopback link (`http://localhost:3000/`) in a
    /// pane whose foreground program is `ssh <destination>` opens it on this
    /// machine through an SSH local forward to that destination.
    ///
    /// `"off"` (the default) opens every link as it is. With `"on"`, such a
    /// link opens as `http://127.0.0.1:<free port>/...`, forwarded by
    /// `ssh -N -L` with the user's own ssh config; if the forward cannot be
    /// made, nothing opens. See [`crate::url_forward`].
    pub remote_url_forwarding: RemoteUrlForwarding,
    /// Close a pane when its program exits, and the window when its last
    /// pane closes. When false, a pane whose program exited stays open with
    /// its last output until it is closed by hand.
    pub close_on_exit: bool,
    /// A program that fails (a non-zero status, or killed by a signal)
    /// within this many milliseconds of starting failed to launch: its pane
    /// stays open with its last output, even with `close_on_exit`, so the
    /// error can be read. `0` turns this off. Default 250.
    pub abnormal_exit_ms: u64,
    /// Window opacity (0.0-1.0, 1.0 = fully opaque)
    pub opacity: f32,
    /// Restore previous session on startup
    pub restore_session: bool,
    /// Open a new tab or split in the directory the focused pane is in, as
    /// its shell reports it (OSC 7), else the directory of the pane's
    /// foreground process. When false, or when neither is usable, a new pane
    /// starts in the directory Ultty was started in.
    pub inherit_working_directory: bool,
    /// Expose the window to assistive technology (screen readers) through
    /// AccessKit (the default). When false Ultty never connects to the
    /// accessibility bus. Read at start only.
    pub accessibility: bool,
    /// On Linux, narrow the Vulkan loader (`VK_DRIVER_FILES`) to the detected
    /// hardware GPU's ICD at startup so unused drivers (such as Mesa's
    /// software rasterizer and `libLLVM`) are not mapped into the process.
    /// Ignored when a Vulkan loader environment variable is already set, and
    /// falls back to all drivers if no matching GPU or ICD is present. Read
    /// at start only.
    pub narrow_vulkan_icd: bool,
    /// Draw the first frames on the CPU via `softbuffer` while the GPU
    /// renderer starts on a background thread, then hand over to the GPU
    /// (ADR 0030). Defaults to `true` on Linux (X11 and Wayland) and `false`
    /// on other platforms until hardware handover is verified there.
    /// `ULTTY_CPU_FIRST_FRAMES=1` forces it on and `ULTTY_CPU_FIRST_FRAMES=0`
    /// forces it off for a single launch. Read at start only.
    pub cpu_first_frames: bool,
    /// Open "New window" in a separate OS process instead of inside the
    /// running process (ADR 0027). Defaults to `false` (multiple windows share
    /// one process and GPU device). Set to `true` for per-window crash
    /// isolation.
    pub window_per_process: bool,
    /// When `true`, launching `ultty` connects to the newest running Ultty
    /// instance and opens a window inside it instead of starting a second
    /// process (ADR 0027). Defaults to `false`; pass `--new-process` to force
    /// a new process even when enabled.
    pub single_instance: bool,
    /// Control-plane token automatically injected into newly spawned panes via
    /// `ULTTY_AUTH_TOKEN` (ADR 0032 Slice 2). Defaults to `"off"`.
    pub scoped_pane_tokens: PaneTokenPolicy,
}

/// Automatic per-pane `ULTTY_AUTH_TOKEN` injection policy (ADR 0032 Slice 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PaneTokenPolicy {
    /// Do not inject a scoped token (default; preserves master token file discovery).
    #[default]
    Off,
    /// Inject a pane-scoped read-only `ULTTY_AUTH_TOKEN`.
    Read,
    /// Inject a pane-scoped read+input `ULTTY_AUTH_TOKEN` so the pane can report
    /// its own status and read or drive only itself.
    ReadInput,
}

impl PaneTokenPolicy {
    /// Permissions granted to an auto-issued pane token, or `None` when disabled.
    pub fn permissions(self) -> Option<Vec<ultty_protocol::control::ControlPermission>> {
        use ultty_protocol::control::ControlPermission;
        match self {
            Self::Off => None,
            Self::Read => Some(vec![ControlPermission::Read]),
            Self::ReadInput => Some(vec![ControlPermission::Read, ControlPermission::Input]),
        }
    }
}

impl std::str::FromStr for PaneTokenPolicy {
    type Err = String;

    fn from_str(raw: &str) -> std::result::Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Ok(Self::Off),
            "read" => Ok(Self::Read),
            "read-input" | "read_input" => Ok(Self::ReadInput),
            other => Err(format!(
                "invalid scoped_pane_tokens policy '{other}'; expected off, read, or read-input"
            )),
        }
    }
}

/// Edge (or center) of the monitor where the quick terminal appears (ADR 0028).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuickTerminalPosition {
    /// Anchored to the top edge of the monitor.
    #[default]
    Top,
    /// Anchored to the bottom edge of the monitor.
    Bottom,
    /// Anchored to the left edge of the monitor.
    Left,
    /// Anchored to the right edge of the monitor.
    Right,
    /// Centered on the monitor.
    Center,
}

/// Quick terminal extent along its anchored axis (ADR 0028).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickTerminalSize {
    /// Percentage of the monitor dimension along the position axis (10..=100).
    Percent(u8),
    /// Fixed logical pixels along the position axis (>= 100).
    Pixels(u32),
}

impl Default for QuickTerminalSize {
    fn default() -> Self {
        Self::Percent(40)
    }
}

impl QuickTerminalSize {
    /// Parse a size string such as `"40%"`, `"480px"`, or `"480"`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if let Some(pct) = trimmed.strip_suffix('%') {
            let value: u8 = pct
                .trim()
                .parse()
                .map_err(|_| format!("invalid quick_terminal.size percentage '{raw}'"))?;
            return Ok(Self::Percent(value.clamp(10, 100)));
        }
        let px_str = trimmed.strip_suffix("px").unwrap_or(trimmed).trim();
        let px: u32 = px_str
            .parse()
            .map_err(|_| format!("invalid quick_terminal.size '{raw}'"))?;
        Ok(Self::Pixels(px.max(100)))
    }

    /// Resolve this size into physical pixels along a monitor axis of `monitor_px`.
    pub fn resolve_physical(self, monitor_px: u32, scale_factor: f64, min_px: u32) -> u32 {
        let target = match self {
            Self::Percent(pct) => {
                let pct = u64::from(pct.clamp(10, 100));
                ((u64::from(monitor_px) * pct) / 100) as u32
            }
            Self::Pixels(logical_px) => {
                let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
                    scale_factor
                } else {
                    1.0
                };
                (f64::from(logical_px.max(100)) * scale).round() as u32
            }
        };
        target.clamp(min_px.min(monitor_px), monitor_px.max(1))
    }
}

impl<'de> Deserialize<'de> for QuickTerminalSize {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = QuickTerminalSize;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter
                    .write_str("a percentage string like \"40%\" or a pixel size like \"480px\"")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                QuickTerminalSize::parse(value).map_err(E::custom)
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                let px = u32::try_from(value).unwrap_or(u32::MAX);
                Ok(QuickTerminalSize::Pixels(px.max(100)))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if value <= 0 {
                    return Err(E::custom("quick_terminal.size must be positive"));
                }
                let px = u32::try_from(value).unwrap_or(u32::MAX);
                Ok(QuickTerminalSize::Pixels(px.max(100)))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// Configuration for the quick terminal window (ADR 0028).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct QuickTerminalConfig {
    /// Edge or center of the monitor where the quick terminal is placed.
    /// On Wayland without layer shell this is a hint; compositor rules control placement.
    pub position: QuickTerminalPosition,
    /// Size along the anchored axis (`"40%"` or pixel value).
    pub size: QuickTerminalSize,
    /// Hide the quick terminal automatically when it loses focus.
    pub autohide: bool,
    /// Optional global hotkey in `[keybindings]` syntax (used by X11/macOS/portal slices;
    /// ignored where unsupported).
    pub hotkey: Option<String>,
}

impl Default for QuickTerminalConfig {
    fn default() -> Self {
        Self {
            position: QuickTerminalPosition::Top,
            size: QuickTerminalSize::default(),
            autohide: true,
            hotkey: None,
        }
    }
}

impl QuickTerminalConfig {
    /// Compute the quick terminal's physical `(position, size)` for a monitor
    /// at physical origin `monitor_pos` with physical extent `monitor_size`.
    pub fn compute_geometry(
        &self,
        monitor_pos: (i32, i32),
        monitor_size: (u32, u32),
        scale_factor: f64,
    ) -> ((i32, i32), (u32, u32)) {
        let (mx, my) = monitor_pos;
        let mw = monitor_size.0.max(200);
        let mh = monitor_size.1.max(100);
        let min_w = (200.0 * scale_factor.max(1.0)).round() as u32;
        let min_h = (100.0 * scale_factor.max(1.0)).round() as u32;

        match self.position {
            QuickTerminalPosition::Top => {
                let h = self.size.resolve_physical(mh, scale_factor, min_h);
                ((mx, my), (mw, h))
            }
            QuickTerminalPosition::Bottom => {
                let h = self.size.resolve_physical(mh, scale_factor, min_h);
                ((mx, my + (mh - h) as i32), (mw, h))
            }
            QuickTerminalPosition::Left => {
                let w = self.size.resolve_physical(mw, scale_factor, min_w);
                ((mx, my), (w, mh))
            }
            QuickTerminalPosition::Right => {
                let w = self.size.resolve_physical(mw, scale_factor, min_w);
                ((mx + (mw - w) as i32, my), (w, mh))
            }
            QuickTerminalPosition::Center => {
                let w = self.size.resolve_physical(mw, scale_factor, min_w);
                let h = self.size.resolve_physical(mh, scale_factor, min_h);
                let x = mx + ((mw - w) / 2) as i32;
                let y = my + ((mh - h) / 2) as i32;
                ((x, y), (w, h))
            }
        }
    }
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self {
            scrollback_lines: 10_000,
            url_detection: true,
            copy_on_select: true,
            selection_word_chars: DEFAULT_SELECTION_WORD_CHARS.to_string(),
            bell_visual: true,
            bell_urgent: true,
            cursor_blink: true,
            clipboard_write: ClipboardWrite::Allow,
            remote_url_forwarding: RemoteUrlForwarding::Off,
            close_on_exit: true,
            abnormal_exit_ms: 250,
            opacity: 1.0,
            restore_session: false, // Disabled by default
            inherit_working_directory: true,
            accessibility: true,
            narrow_vulkan_icd: true,
            cpu_first_frames: cfg!(target_os = "linux"),
            window_per_process: false,
            single_instance: false,
            scoped_pane_tokens: PaneTokenPolicy::Off,
        }
    }
}

/// Inline images that programs draw: sixel and Kitty graphics.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ImagesConfig {
    /// Decoded image memory each screen of a pane may hold, in MiB, sixel
    /// and Kitty images together; the oldest images are evicted past it.
    /// 0 turns images off: both protocols are ignored, and Kitty graphics
    /// queries get no reply, so programs fall back to text.
    pub storage_limit: usize,
}

impl Default for ImagesConfig {
    fn default() -> Self {
        Self {
            storage_limit: crate::grid::MAX_IMAGE_STORE_BYTES >> 20,
        }
    }
}

impl ImagesConfig {
    /// The per-screen limit in bytes; values too large to count are
    /// clamped.
    pub fn storage_limit_bytes(&self) -> usize {
        self.storage_limit.saturating_mul(1 << 20)
    }
}

/// The `[log]` section: Ultty's log file and filter. See
/// [`crate::logging::LogSettings`] for how the environment overrides it.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LogConfig {
    /// Write the log file as well as stderr.
    pub file: bool,
    /// Where the log file goes instead of the state directory.
    pub path: Option<PathBuf>,
    /// Filter directives, as in `RUST_LOG`; the default is
    /// [`crate::logging::DEFAULT_LOG_FILTER`].
    pub level: Option<String>,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            file: true,
            path: None,
            level: None,
        }
    }
}

impl LogConfig {
    /// Read just `[log]` from the config file, before logging starts. A
    /// missing or unreadable file gives the defaults; [`Config::load`]
    /// reports its errors once logging is up.
    pub fn load() -> Self {
        #[derive(Deserialize)]
        struct LogOnly {
            #[serde(default)]
            log: LogConfig,
        }
        Config::config_path()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|contents| toml::from_str::<LogOnly>(&contents).ok())
            .map(|only| only.log)
            .unwrap_or_default()
    }
}

/// What programs in the terminal are told about it.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    /// `TERM` for shells and commands started in new tabs (splits share
    /// their tab's).
    ///
    /// `"xterm-256color"` (the default) is installed almost everywhere.
    /// `"xterm-ultty"` describes what Ultty implements more accurately, but
    /// needs its terminfo entry on every host it reaches, including hosts
    /// reached over ssh.
    pub term: String,
    /// Whether bash, zsh and fish shells that Ultty starts load the shell
    /// integration (prompt marks and working-directory reports) by
    /// themselves. Applies to tabs opened after a config reload.
    pub shell_integration: ShellIntegration,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            term: crate::grid::DEFAULT_TERMINAL_NAME.to_string(),
            shell_integration: ShellIntegration::default(),
        }
    }
}

/// Whether Ultty injects its shell integration into the shells it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellIntegration {
    /// Inject into bash, zsh and fish; leave other shells alone.
    #[default]
    Auto,
    /// Start every shell as it is.
    Off,
}

impl TerminalConfig {
    /// Fall back to the default `term`, with a warning, unless it is a
    /// plausible terminfo name: 1 to 64 ASCII letters, digits, `.`, `_`,
    /// `+` or `-`. Anything else could not name an entry and would break
    /// every program that looks `TERM` up.
    pub fn validate_term(&mut self) {
        let valid = (1..=64).contains(&self.term.len())
            && self
                .term
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b));
        if !valid {
            let default = Self::default().term;
            warn!(
                "terminal.term {:?} is not a terminfo name; using {}",
                self.term, default
            );
            self.term = default;
        }
    }
}

/// Largest `behavior.scrollback_lines` accepted. History is stored
/// compactly, but a million long lines is still hundreds of megabytes per
/// pane.
pub const MAX_SCROLLBACK_LINES: usize = 1_000_000;

impl BehaviorConfig {
    /// Clamp `scrollback_lines` to [`MAX_SCROLLBACK_LINES`], warning when it
    /// was larger.
    pub fn clamp_scrollback(&mut self) {
        if self.scrollback_lines > MAX_SCROLLBACK_LINES {
            warn!(
                "behavior.scrollback_lines {} is too large; using {}",
                self.scrollback_lines, MAX_SCROLLBACK_LINES
            );
            self.scrollback_lines = MAX_SCROLLBACK_LINES;
        }
    }

    /// Put back the settings a reload cannot apply (`accessibility`,
    /// `narrow_vulkan_icd`, `cpu_first_frames`) from `running`, so the config
    /// describes the app as it is. Returns whether the reloaded file asked for
    /// something different, which takes effect after a restart.
    pub fn keep_start_only(&mut self, running: &BehaviorConfig) -> bool {
        let changed = self.accessibility != running.accessibility
            || self.narrow_vulkan_icd != running.narrow_vulkan_icd
            || self.cpu_first_frames != running.cpu_first_frames;
        self.accessibility = running.accessibility;
        self.narrow_vulkan_icd = running.narrow_vulkan_icd;
        self.cpu_first_frames = running.cpu_first_frames;
        changed
    }
}

/// Resolve whether CPU first frames are enabled from `config_default` and an
/// optional `ULTTY_CPU_FIRST_FRAMES` environment value: `"1"` forces on,
/// `"0"` forces off, and any other value (or unset) keeps `config_default`.
pub fn resolve_cpu_first_frames(config_default: bool, env: Option<&std::ffi::OsStr>) -> bool {
    match env.and_then(|value| value.to_str()) {
        Some("1") => true,
        Some("0") => false,
        _ => config_default,
    }
}

/// Policy for clipboard writes requested by programs (OSC 52).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClipboardWrite {
    /// The focused pane may set the clipboard.
    #[default]
    Allow,
    /// OSC 52 writes are ignored.
    Deny,
}

/// Policy for opening a remote pane's loopback links through an SSH forward
/// (`behavior.remote_url_forwarding`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteUrlForwarding {
    /// Links open as they are, on this machine.
    #[default]
    Off,
    /// A loopback link in a pane running `ssh` opens through a local forward
    /// to the pane's ssh destination.
    On,
}

/// Launch profiles configuration.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct ProfilesConfig {
    /// Default profile to use when launching
    pub default: Option<String>,
    /// Named profiles
    #[serde(flatten)]
    pub profiles: HashMap<String, LaunchProfile>,
}

/// A launch profile defines a set of tools/tabs to open.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct LaunchProfile {
    /// Profile name (for display)
    pub name: String,
    /// Working directory for all tabs (if not overridden)
    pub working_dir: Option<String>,
    /// Tabs to create
    pub tabs: Vec<TabConfig>,
}

/// Configuration for a single tab in a launch profile.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct TabConfig {
    /// Tab title
    pub title: Option<String>,
    /// Command to run (defaults to shell)
    pub command: Option<String>,
    /// Arguments for the command
    pub args: Vec<String>,
    /// Working directory (overrides profile default)
    pub working_dir: Option<String>,
    /// Panes in this tab (for splits)
    pub panes: Vec<PaneConfig>,
}

/// Configuration for a pane in a tab.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct PaneConfig {
    /// Command to run
    pub command: Option<String>,
    /// Arguments
    pub args: Vec<String>,
    /// Working directory
    pub working_dir: Option<String>,
    /// Split direction ("horizontal" or "vertical")
    pub split: Option<String>,
}

/// RGB color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Parse from hex string like "#RRGGBB" or "RRGGBB".
    pub fn from_hex(s: &str) -> Option<Self> {
        let s = s.trim_start_matches('#');
        if s.len() != 6 || !s.is_ascii() {
            return None;
        }

        let r = u8::from_str_radix(&s[0..2], 16).ok()?;
        let g = u8::from_str_radix(&s[2..4], 16).ok()?;
        let b = u8::from_str_radix(&s[4..6], 16).ok()?;

        Some(Self { r, g, b })
    }

    /// Convert to f32 components (0.0-1.0).
    pub fn to_f32(&self) -> (f32, f32, f32) {
        (
            self.r as f32 / 255.0,
            self.g as f32 / 255.0,
            self.b as f32 / 255.0,
        )
    }
}

/// RGBA color with alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl RgbaColor {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Parse from hex string like "#RRGGBBAA" or "#RRGGBB".
    pub fn from_hex(s: &str) -> Option<Self> {
        let s = s.trim_start_matches('#');
        match s.len() {
            6 => {
                let rgb = RgbColor::from_hex(s)?;
                Some(Self {
                    r: rgb.r,
                    g: rgb.g,
                    b: rgb.b,
                    a: 255,
                })
            }
            8 if s.is_ascii() => {
                let r = u8::from_str_radix(&s[0..2], 16).ok()?;
                let g = u8::from_str_radix(&s[2..4], 16).ok()?;
                let b = u8::from_str_radix(&s[4..6], 16).ok()?;
                let a = u8::from_str_radix(&s[6..8], 16).ok()?;
                Some(Self { r, g, b, a })
            }
            _ => None,
        }
    }

    /// Convert to f32 components (0.0-1.0).
    pub fn to_f32(&self) -> (f32, f32, f32, f32) {
        (
            self.r as f32 / 255.0,
            self.g as f32 / 255.0,
            self.b as f32 / 255.0,
            self.a as f32 / 255.0,
        )
    }
}

fn parse_override_value(raw_value: &str) -> toml::Value {
    let trimmed = raw_value.trim();
    if trimmed.is_empty() {
        return toml::Value::String(String::new());
    }
    let snippet = format!("v = {trimmed}");
    if let Ok(mut table) = toml::from_str::<toml::Table>(&snippet) {
        if let Some(value) = table.remove("v") {
            return value;
        }
    }
    toml::Value::String(trimmed.to_owned())
}

fn apply_override(root: &mut toml::Table, spec: &str) -> Result<(), ConfigError> {
    let Some((raw_key, raw_value)) = spec.split_once('=') else {
        return Err(ConfigError::Override(format!(
            "'{spec}' must be in KEY=VALUE form"
        )));
    };
    let key = raw_key.trim();
    let segments: Vec<&str> = key.split('.').collect();
    if key.is_empty() || segments.iter().any(|segment| segment.is_empty()) {
        return Err(ConfigError::Override(format!(
            "invalid config key '{key}' in '{spec}'"
        )));
    }
    if !CONFIG_SECTIONS.contains(&segments[0]) {
        return Err(ConfigError::Override(format!(
            "unknown config section '{}' in '{spec}'",
            segments[0]
        )));
    }

    let value = parse_override_value(raw_value);
    if segments.len() < 2 && !value.is_table() {
        return Err(ConfigError::Override(format!(
            "'{key}' must name a key inside a section (for example, font.size=16)"
        )));
    }

    let mut current = root;
    for segment in &segments[..segments.len() - 1] {
        let entry = current
            .entry((*segment).to_owned())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let Some(table) = entry.as_table_mut() else {
            return Err(ConfigError::Override(format!(
                "cannot set '{key}': '{segment}' is not a table"
            )));
        };
        current = table;
    }

    let leaf = segments[segments.len() - 1];
    current.insert(leaf.to_owned(), value);
    Ok(())
}

/// Configuration error.
#[derive(Debug)]
pub enum ConfigError {
    /// Failed to read the configuration file from disk.
    Io(std::io::Error),
    /// Failed to parse TOML or deserialize into [`Config`].
    Parse(toml::de::Error),
    /// Invalid CLI `-o` / `--option` override syntax or key path.
    Override(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "IO error: {}", e),
            ConfigError::Parse(e) => write!(f, "Parse error: {}", e),
            ConfigError::Override(msg) => write!(f, "Invalid config override: {}", msg),
        }
    }
}

impl std::error::Error for ConfigError {}

// Custom deserializer for RgbColor
fn deserialize_color<'de, D>(deserializer: D) -> Result<RgbColor, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    RgbColor::from_hex(&s).ok_or_else(|| serde::de::Error::custom("invalid color format"))
}

fn deserialize_optional_color<'de, D>(deserializer: D) -> Result<Option<RgbColor>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    RgbColor::from_hex(&s)
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("invalid color format"))
}

// Custom deserializer for RgbaColor
fn deserialize_color_with_alpha<'de, D>(deserializer: D) -> Result<RgbaColor, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    RgbaColor::from_hex(&s).ok_or_else(|| serde::de::Error::custom("invalid color format"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config() {
        let config = Config::default();
        assert_eq!(config.font.family, DEFAULT_FONT_FAMILY);
        assert_eq!(config.font.size, 11.0);
        assert_eq!(config.font.emoji, "", "picked from the installed fonts");
        assert_eq!(config.behavior.scrollback_lines, 10_000);
    }

    #[test]
    fn abnormal_exit_window_defaults_to_250_ms_and_zero_turns_it_off() {
        assert_eq!(Config::default().behavior.abnormal_exit_ms, 250);
        let unset: Config = toml::from_str("[behavior]\nclose_on_exit = true\n").unwrap();
        assert_eq!(unset.behavior.abnormal_exit_ms, 250);
        let off: Config = toml::from_str("[behavior]\nabnormal_exit_ms = 0\n").unwrap();
        assert_eq!(off.behavior.abnormal_exit_ms, 0);
    }

    #[test]
    fn terminal_term_defaults_to_xterm_256color() {
        assert_eq!(Config::default().terminal.term, "xterm-256color");
        let config: Config = toml::from_str("[behavior]\nopacity = 1.0\n").unwrap();
        assert_eq!(config.terminal.term, "xterm-256color");
    }

    #[test]
    fn font_style_families_and_features_are_read_from_the_font_section() {
        let config: Config = toml::from_str(
            "[font]\nfamily = \"Fira Code\"\nbold_family = \"Fira Code SemiBold\"\n\
             italic_family = \"Victor Mono\"\nbold_italic_family = \"Victor Mono Bold\"\n\
             features = [\"calt\", \"-liga\", \"ss01\", \"zero\"]\n",
        )
        .unwrap();
        assert_eq!(config.font.bold_family, "Fira Code SemiBold");
        assert_eq!(config.font.italic_family, "Victor Mono");
        assert_eq!(config.font.bold_italic_family, "Victor Mono Bold");
        assert_eq!(config.font.features, ["calt", "-liga", "ss01", "zero"]);

        let unset: Config = toml::from_str("[font]\nfamily = \"Fira Code\"\n").unwrap();
        assert!(unset.font.bold_family.is_empty());
        assert!(unset.font.features.is_empty());
    }

    #[test]
    fn font_features_parse_signs_and_values() {
        let feature = |tag: &[u8; 4], value| Some(FontFeature { tag: *tag, value });
        assert_eq!(FontFeature::parse("calt"), feature(b"calt", 1));
        assert_eq!(FontFeature::parse("+calt"), feature(b"calt", 1));
        assert_eq!(FontFeature::parse("-liga"), feature(b"liga", 0));
        assert_eq!(FontFeature::parse(" ss01=2 "), feature(b"ss01", 2));
        assert_eq!(FontFeature::parse("zero=0"), feature(b"zero", 0));
        for bad in [
            "", "-", "lig", "ligas", "-liga=1", "ss01=", "ss01=x", "ss01=-1", "a\tbc",
        ] {
            assert_eq!(FontFeature::parse(bad), None, "for {bad:?}");
        }
    }

    #[test]
    fn codepoint_ranges_parse() {
        assert_eq!(
            parse_codepoint_range("U+E0A0"),
            Some('\u{E0A0}'..='\u{E0A0}')
        );
        assert_eq!(
            parse_codepoint_range("u+e0a0-U+E0A3"),
            Some('\u{E0A0}'..='\u{E0A3}')
        );
        assert_eq!(
            parse_codepoint_range("U+1F600"),
            Some('\u{1F600}'..='\u{1F600}')
        );
        for bad in [
            "",
            "E0A0",
            "U+",
            "U+XYZ",
            "U+E0A3-U+E0A0",
            "U+D800",
            "U+110000",
            "U+E0A0-",
            "U+E0A0 U+E0A3",
        ] {
            assert_eq!(parse_codepoint_range(bad), None, "for {bad:?}");
        }
    }

    #[test]
    fn codepoint_map_is_read_and_bad_entries_are_skipped() {
        let config: Config = toml::from_str(
            "[[font.codepoint_map]]\nrange = \"U+E000-U+F8FF\"\nfamily = \"Symbols\"\n\
             [[font.codepoint_map]]\nrange = \"nope\"\nfamily = \"X\"\n\
             [[font.codepoint_map]]\nrange = \"U+41\"\nfamily = \"\"\n\
             [[font.codepoint_map]]\nrange = \"U+41\"\nfamily = \"Serif\"\n",
        )
        .unwrap();
        assert_eq!(config.font.codepoint_map.len(), 4);
        assert_eq!(
            parse_codepoint_map(&config.font.codepoint_map),
            [
                ('\u{E000}'..='\u{F8FF}', "Symbols".to_string()),
                ('A'..='A', "Serif".to_string()),
            ]
        );
    }

    #[test]
    fn bad_font_features_are_skipped_and_the_rest_keep_their_order() {
        let entries: Vec<String> = ["calt", "nope!", "-liga", "ss01=2"]
            .map(String::from)
            .into();
        let tags: Vec<_> = parse_font_features(&entries)
            .iter()
            .map(|f| (f.tag, f.value))
            .collect();
        assert_eq!(tags, [(*b"calt", 1), (*b"liga", 0), (*b"ss01", 2)]);
    }

    #[test]
    fn terminal_term_is_read_from_the_terminal_section() {
        let config: Config = toml::from_str("[terminal]\nterm = \"xterm-ultty\"\n").unwrap();
        assert_eq!(config.terminal.term, "xterm-ultty");
    }

    #[test]
    fn shell_integration_defaults_to_auto_and_parses_off() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.terminal.shell_integration, ShellIntegration::Auto);
        let config: Config = toml::from_str("[terminal]\nshell_integration = \"off\"").unwrap();
        assert_eq!(config.terminal.shell_integration, ShellIntegration::Off);
        let config: Config = toml::from_str("[terminal]\nshell_integration = \"auto\"").unwrap();
        assert_eq!(config.terminal.shell_integration, ShellIntegration::Auto);
        assert!(toml::from_str::<Config>("[terminal]\nshell_integration = \"sometimes\"").is_err());
    }

    #[test]
    fn invalid_terminal_term_falls_back_to_the_default() {
        for bad in ["", "xterm 256color", "a=b", "x\u{0}y", &"x".repeat(65)] {
            let mut terminal = TerminalConfig {
                term: bad.to_string(),
                ..TerminalConfig::default()
            };
            terminal.validate_term();
            assert_eq!(terminal.term, "xterm-256color", "for {bad:?}");
        }
        let mut terminal = TerminalConfig {
            term: "xterm-ultty".to_string(),
            ..TerminalConfig::default()
        };
        terminal.validate_term();
        assert_eq!(terminal.term, "xterm-ultty");
    }

    #[test]
    fn parse_rgb_color() {
        let color = RgbColor::from_hex("#FF8800").unwrap();
        assert_eq!(color.r, 0xFF);
        assert_eq!(color.g, 0x88);
        assert_eq!(color.b, 0x00);

        let color = RgbColor::from_hex("AABBCC").unwrap();
        assert_eq!(color.r, 0xAA);
        assert_eq!(color.g, 0xBB);
        assert_eq!(color.b, 0xCC);
    }

    #[test]
    fn parse_rgba_color() {
        let color = RgbaColor::from_hex("#FF880080").unwrap();
        assert_eq!(color.r, 0xFF);
        assert_eq!(color.g, 0x88);
        assert_eq!(color.b, 0x00);
        assert_eq!(color.a, 0x80);

        // 6-char falls back to full alpha
        let color = RgbaColor::from_hex("#FF8800").unwrap();
        assert_eq!(color.a, 255);
    }

    #[test]
    fn parse_keybinding() {
        let kb = KeybindingConfig::parse_keybinding("ctrl+shift+c").unwrap();
        assert!(kb.ctrl);
        assert!(kb.shift);
        assert!(!kb.alt);
        assert_eq!(kb.key, "c");

        let kb = KeybindingConfig::parse_keybinding("alt+enter").unwrap();
        assert!(kb.alt);
        assert!(!kb.ctrl);
        assert_eq!(kb.key, "enter");
    }

    #[test]
    fn palette_to_array() {
        let palette = PaletteConfig::default();
        let array = palette.to_array();
        assert_eq!(array.len(), 16);
        assert_eq!(array[0], palette.black);
        assert_eq!(array[15], palette.bright_white);
    }

    #[test]
    fn parse_toml_config() {
        let toml_str = r##"
[colors]
foreground = "#00FF00"
background = "#000000"

[font]
family = "Fira Code"
size = 16.0
emoji = "Twemoji"

[keybindings]
copy = "ctrl+c"
"##;

        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.colors.foreground.r, 0x00);
        assert_eq!(config.colors.foreground.g, 0xFF);
        assert_eq!(config.font.family, "Fira Code");
        assert_eq!(config.font.size, 16.0);
        assert_eq!(config.font.emoji, "Twemoji");
        assert_eq!(config.keybindings.copy, "ctrl+c");
    }

    #[test]
    fn font_size_is_clamped_to_sane_range() {
        assert_eq!(clamp_font_size(0.0), MIN_FONT_SIZE);
        assert_eq!(clamp_font_size(-3.0), MIN_FONT_SIZE);
        assert_eq!(clamp_font_size(1.0e9), MAX_FONT_SIZE);
        assert_eq!(clamp_font_size(f32::NAN), FontConfig::default().size);
        assert_eq!(clamp_font_size(14.0), 14.0);

        let mut font = FontConfig {
            size: 0.0,
            ..Default::default()
        };
        font.clamp_size();
        assert_eq!(font.size, MIN_FONT_SIZE);
    }

    #[test]
    fn loaded_config_clamps_font_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[font]\nsize = 0.0\n").unwrap();

        let config = Config::load_from_path(&path).unwrap();

        assert_eq!(config.font.size, MIN_FONT_SIZE);
    }

    #[test]
    fn test_loaded_font_metrics_preserve_explicit_sizes_and_default_by_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for (font, mode, size) in [
            ("", FontMetricsMode::Points, 11.0),
            ("size = 14.0", FontMetricsMode::Points, 14.0),
            ("metrics = 'legacy'", FontMetricsMode::Legacy, 14.0),
            (
                "metrics = 'legacy'\nsize = 11.0",
                FontMetricsMode::Legacy,
                11.0,
            ),
            ("metrics = 'points'", FontMetricsMode::Points, 11.0),
        ] {
            std::fs::write(&path, format!("[font]\n{font}\n")).unwrap();
            let config = Config::load_from_path(&path).unwrap();

            assert_eq!(config.font.metrics, mode, "{font}");
            assert_eq!(config.font.size, size, "{font}");
        }
    }

    #[test]
    fn image_storage_limit_is_in_mib_and_defaults_to_256() {
        assert_eq!(
            Config::default().images.storage_limit_bytes(),
            crate::grid::MAX_IMAGE_STORE_BYTES
        );
        let config: Config = toml::from_str("[images]\nstorage_limit = 0\n").unwrap();
        assert_eq!(config.images.storage_limit_bytes(), 0);
        let config: Config = toml::from_str("[images]\nstorage_limit = 64\n").unwrap();
        assert_eq!(config.images.storage_limit_bytes(), 64 << 20);
    }

    #[test]
    fn loaded_config_clamps_line_height_and_scrollback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[font]\nline_height = 0.0\n[behavior]\nscrollback_lines = 99999999999\n",
        )
        .unwrap();

        let config = Config::load_from_path(&path).unwrap();

        assert_eq!(config.font.line_height, MIN_LINE_HEIGHT);
        assert_eq!(config.behavior.scrollback_lines, MAX_SCROLLBACK_LINES);

        let mut font = FontConfig {
            line_height: f32::NAN,
            ..Default::default()
        };
        font.clamp_line_height();
        assert_eq!(font.line_height, 1.0);
        font.line_height = 1.4;
        font.clamp_line_height();
        assert_eq!(font.line_height, 1.4);
    }

    fn load_colors(dir: &std::path::Path, toml: &str) -> ColorConfig {
        let path = dir.join("config.toml");
        std::fs::write(&path, toml).unwrap();
        Config::load_from_path(&path).unwrap().colors
    }

    #[test]
    fn config_theme_is_applied_by_any_spelling_of_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let colors = load_colors(dir.path(), "[colors]\ntheme = \"Rose Pine\"\n");
        assert_eq!(colors.theme.as_deref(), Some("rose-pine"));
        assert_eq!(colors.background, RgbColor::from_hex("#191724").unwrap());
        assert_eq!(colors.get_theme("ROSE_PINE").unwrap().name, "Rose Pine");
    }

    #[test]
    fn explicit_colors_win_over_the_theme_and_no_theme_leaves_them_alone() {
        let dir = tempfile::tempdir().unwrap();
        let colors = load_colors(
            dir.path(),
            "[colors]\ntheme = \"dracula\"\nbackground = \"#010203\"\n[colors.palette]\nred = \"#aa0000\"\n",
        );
        assert_eq!(colors.background, RgbColor::new(1, 2, 3));
        assert_eq!(colors.foreground, RgbColor::from_hex("#f8f8f2").unwrap());
        assert_eq!(colors.palette.red, RgbColor::new(0xaa, 0, 0));
        assert_eq!(colors.palette.green, RgbColor::from_hex("#50fa7b").unwrap());

        let plain = load_colors(dir.path(), "[colors]\nbackground = \"#010203\"\n");
        assert_eq!(plain.background, RgbColor::new(1, 2, 3));
        assert_eq!(plain.foreground, ColorConfig::default().foreground);
    }

    #[test]
    fn a_theme_in_the_user_themes_directory_replaces_the_bundled_one() {
        let dir = tempfile::tempdir().unwrap();
        let themes = dir.path().join("themes");
        std::fs::create_dir(&themes).unwrap();
        let dracula = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("themes/dracula.toml"),
        )
        .unwrap()
        .replace("#282a36", "#123456");
        std::fs::write(themes.join("Dracula.toml"), dracula).unwrap();

        let colors = load_colors(dir.path(), "[colors]\ntheme = \"dracula\"\n");

        assert_eq!(colors.background, RgbColor::new(0x12, 0x34, 0x56));
        assert!(
            colors.theme_names().contains(&"nord".to_owned()),
            "bundled themes remain"
        );
    }

    #[test]
    fn color_hex_with_multibyte_text_is_rejected_not_a_panic() {
        assert_eq!(RgbColor::from_hex("é€x"), None);
        assert_eq!(RgbaColor::from_hex("éééé"), None);
    }

    #[test]
    fn loaded_config_rejects_an_invalid_terminal_term() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[terminal]\nterm = \"not a name\"\n").unwrap();

        let config = Config::load_from_path(&path).unwrap();

        assert_eq!(config.terminal.term, "xterm-256color");
    }

    #[test]
    fn clipboard_write_defaults_to_allow_and_parses_deny() {
        assert_eq!(
            Config::default().behavior.clipboard_write,
            ClipboardWrite::Allow
        );

        let config: Config = toml::from_str("[behavior]\nclipboard_write = \"deny\"\n").unwrap();
        assert_eq!(config.behavior.clipboard_write, ClipboardWrite::Deny);

        assert!(toml::from_str::<Config>("[behavior]\nclipboard_write = \"maybe\"\n").is_err());
    }

    #[test]
    fn remote_url_forwarding_defaults_to_off_and_parses_on() {
        assert_eq!(
            Config::default().behavior.remote_url_forwarding,
            RemoteUrlForwarding::Off
        );
        let unset: Config = toml::from_str("[behavior]\nclipboard_write = \"deny\"\n").unwrap();
        assert_eq!(
            unset.behavior.remote_url_forwarding,
            RemoteUrlForwarding::Off
        );

        let on: Config = toml::from_str("[behavior]\nremote_url_forwarding = \"on\"\n").unwrap();
        assert_eq!(on.behavior.remote_url_forwarding, RemoteUrlForwarding::On);
        let off: Config = toml::from_str("[behavior]\nremote_url_forwarding = \"off\"\n").unwrap();
        assert_eq!(off.behavior.remote_url_forwarding, RemoteUrlForwarding::Off);

        for invalid in ["\"ask\"", "\"On\"", "true"] {
            let raw = format!("[behavior]\nremote_url_forwarding = {invalid}\n");
            assert!(toml::from_str::<Config>(&raw).is_err(), "{invalid}");
        }
    }

    #[test]
    fn cursor_blink_defaults_on_and_can_be_turned_off() {
        assert!(Config::default().behavior.cursor_blink);

        let config: Config = toml::from_str("[behavior]\ncursor_blink = false\n").unwrap();
        assert!(!config.behavior.cursor_blink);
    }

    #[test]
    fn accessibility_is_on_unless_turned_off() {
        // On by default since the adapter's idle wakeups were traced to
        // blocking 1.7.0 and pinned away
        // (docs/perf/2026-11-08-accessibility-adapter.md).
        assert!(Config::default().behavior.accessibility);
        let config: Config = toml::from_str("[behavior]\ncursor_blink = false\n").unwrap();
        assert!(config.behavior.accessibility);

        let config: Config = toml::from_str("[behavior]\naccessibility = false\n").unwrap();
        assert!(!config.behavior.accessibility);
    }

    #[test]
    fn reload_keeps_the_running_accessibility_setting() {
        let running = BehaviorConfig {
            accessibility: false,
            ..BehaviorConfig::default()
        };
        let mut reloaded = BehaviorConfig {
            accessibility: true,
            cursor_blink: false,
            ..BehaviorConfig::default()
        };

        assert!(reloaded.keep_start_only(&running));
        assert!(!reloaded.accessibility);
        // Settings that do apply on reload are left alone.
        assert!(!reloaded.cursor_blink);

        assert!(!reloaded.keep_start_only(&running));
    }

    #[test]
    fn narrow_vulkan_icd_defaults_on_and_stays_start_only() {
        assert!(Config::default().behavior.narrow_vulkan_icd);
        let config: Config = toml::from_str("[behavior]\nnarrow_vulkan_icd = false\n").unwrap();
        assert!(!config.behavior.narrow_vulkan_icd);

        let running = BehaviorConfig {
            narrow_vulkan_icd: false,
            ..BehaviorConfig::default()
        };
        let mut reloaded = BehaviorConfig::default();
        assert!(reloaded.keep_start_only(&running));
        assert!(!reloaded.narrow_vulkan_icd);
    }

    #[test]
    fn cpu_first_frames_defaults_by_platform_parses_and_stays_start_only() {
        let expected_default = cfg!(target_os = "linux");
        assert_eq!(
            Config::default().behavior.cpu_first_frames,
            expected_default
        );
        let toggled = !expected_default;
        let config: Config =
            toml::from_str(&format!("[behavior]\ncpu_first_frames = {toggled}\n")).unwrap();
        assert_eq!(config.behavior.cpu_first_frames, toggled);

        let running = BehaviorConfig {
            cpu_first_frames: toggled,
            ..BehaviorConfig::default()
        };
        let mut reloaded = BehaviorConfig::default();
        assert!(reloaded.keep_start_only(&running));
        assert_eq!(reloaded.cpu_first_frames, toggled);
        assert!(!reloaded.keep_start_only(&running));
    }

    #[test]
    fn cpu_first_frames_env_override_takes_precedence_over_config() {
        use std::ffi::OsStr;

        assert!(!resolve_cpu_first_frames(false, None));
        assert!(resolve_cpu_first_frames(true, None));
        assert!(resolve_cpu_first_frames(false, Some(OsStr::new("1"))));
        assert!(resolve_cpu_first_frames(true, Some(OsStr::new("1"))));
        assert!(!resolve_cpu_first_frames(false, Some(OsStr::new("0"))));
        assert!(!resolve_cpu_first_frames(true, Some(OsStr::new("0"))));
        assert!(!resolve_cpu_first_frames(false, Some(OsStr::new(""))));
        assert!(resolve_cpu_first_frames(true, Some(OsStr::new("maybe"))));
    }

    #[test]
    fn config_with_retired_tmux_table_still_loads() {
        let config: Config =
            toml::from_str("[tmux]\npassthrough = true\n[font]\nfamily = \"Fira Code\"\n").unwrap();
        assert_eq!(config.font.family, "Fira Code");
    }

    #[test]
    fn default_keybindings_do_not_conflict() {
        assert_eq!(
            KeybindingConfig::default().duplicate_bindings(),
            Vec::<(String, Vec<String>)>::new()
        );
    }

    #[test]
    fn duplicate_bindings_detected() {
        let keybindings = KeybindingConfig {
            copy: "ctrl+shift+c".to_string(),
            paste: "ctrl+shift+c".to_string(),
            ..Default::default()
        };

        let duplicates = keybindings.duplicate_bindings();
        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates[0].0, "ctrl+shift+c");
        assert!(duplicates[0].1.contains(&"copy".to_string()));
        assert!(duplicates[0].1.contains(&"paste".to_string()));
    }

    #[test]
    fn test_window_per_process_defaults_false_and_parses() {
        assert!(!BehaviorConfig::default().window_per_process);
        let config: Config = toml::from_str("[behavior]\nwindow_per_process = true\n").unwrap();
        assert!(config.behavior.window_per_process);
    }

    #[test]
    fn test_single_instance_defaults_false_and_parses() {
        assert!(!BehaviorConfig::default().single_instance);
        let config: Config = toml::from_str("[behavior]\nsingle_instance = true\n").unwrap();
        assert!(config.behavior.single_instance);
    }

    #[test]
    fn test_selection_word_chars_defaults_and_parses() {
        assert_eq!(
            BehaviorConfig::default().selection_word_chars,
            DEFAULT_SELECTION_WORD_CHARS
        );
        let config: Config =
            toml::from_str("[behavior]\nselection_word_chars = \"_-./:\"\n").unwrap();
        assert_eq!(config.behavior.selection_word_chars, "_-./:");
        let empty: Config = toml::from_str("[behavior]\nselection_word_chars = \"\"\n").unwrap();
        assert_eq!(empty.behavior.selection_word_chars, "");
    }

    #[test]
    fn test_quick_terminal_config_defaults_parsing_and_geometry() {
        let default = QuickTerminalConfig::default();
        assert_eq!(default.position, QuickTerminalPosition::Top);
        assert_eq!(default.size, QuickTerminalSize::Percent(40));
        assert!(default.autohide);
        assert_eq!(default.hotkey, None);

        let parsed: Config = toml::from_str(
            r#"
[quick_terminal]
position = "right"
size = "35%"
autohide = false
hotkey = "ctrl+grave"
"#,
        )
        .unwrap();
        assert_eq!(parsed.quick_terminal.position, QuickTerminalPosition::Right);
        assert_eq!(parsed.quick_terminal.size, QuickTerminalSize::Percent(35));
        assert!(!parsed.quick_terminal.autohide);
        assert_eq!(parsed.quick_terminal.hotkey.as_deref(), Some("ctrl+grave"));

        let px_parsed: Config =
            toml::from_str("[quick_terminal]\nposition = \"bottom\"\nsize = \"450px\"\n").unwrap();
        assert_eq!(
            px_parsed.quick_terminal.size,
            QuickTerminalSize::Pixels(450)
        );

        assert_eq!(
            default.compute_geometry((0, 0), (1280, 800), 1.0),
            ((0, 0), (1280, 320))
        );
        assert_eq!(
            px_parsed
                .quick_terminal
                .compute_geometry((100, 50), (1920, 1080), 1.0),
            ((100, 680), (1920, 450))
        );
        let left = QuickTerminalConfig {
            position: QuickTerminalPosition::Left,
            size: QuickTerminalSize::Percent(25),
            ..Default::default()
        };
        assert_eq!(
            left.compute_geometry((1920, 0), (1600, 900), 1.0),
            ((1920, 0), (400, 900))
        );
        let right = QuickTerminalConfig {
            position: QuickTerminalPosition::Right,
            size: QuickTerminalSize::Percent(25),
            ..Default::default()
        };
        assert_eq!(
            right.compute_geometry((1920, 0), (1600, 900), 1.0),
            ((3120, 0), (400, 900))
        );
        let center = QuickTerminalConfig {
            position: QuickTerminalPosition::Center,
            size: QuickTerminalSize::Percent(50),
            ..Default::default()
        };
        assert_eq!(
            center.compute_geometry((0, 0), (1200, 800), 1.0),
            ((300, 200), (600, 400))
        );
    }

    #[test]
    fn reload_refuses_a_broken_default_file_instead_of_using_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[behavior]\nscrollback_lines = 200000\n").unwrap();
        let config = Config::reload_from(None, Some(path.clone()), &[]).unwrap();
        assert_eq!(config.behavior.scrollback_lines, 200_000);

        std::fs::write(&path, "[behavior]\nscrollback_lines = \"200000\n").unwrap();
        assert!(matches!(
            Config::reload_from(None, Some(path.clone()), &[]),
            Err(ConfigError::Parse(_))
        ));

        std::fs::write(&path, b"\xff\xfe").unwrap();
        assert!(matches!(
            Config::reload_from(None, Some(path), &[]),
            Err(ConfigError::Io(_))
        ));
    }

    #[test]
    fn test_load_with_options_custom_path_and_missing_file_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.toml");
        std::fs::write(
            &path,
            "[font]\nsize = 17.5\n[terminal]\nterm = \"xterm-ultty\"\n",
        )
        .unwrap();

        let config = Config::load_with_options(Some(&path), &[]).unwrap();
        assert_eq!(config.font.size, 17.5);
        assert_eq!(config.terminal.term, "xterm-ultty");

        let missing = dir.path().join("does-not-exist.toml");
        let err = Config::load_with_options(Some(&missing), &[]).unwrap_err();
        assert!(matches!(err, ConfigError::Io(_)));
    }

    #[test]
    fn test_load_with_options_applies_typed_bare_and_repeated_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.toml");
        std::fs::write(
            &path,
            "[font]\nsize = 12.0\n[behavior]\ncursor_blink = true\nopacity = 1.0\n",
        )
        .unwrap();

        let overrides = vec![
            "font.size=18".to_owned(),
            "font.size=20.5".to_owned(),
            "behavior.cursor_blink=false".to_owned(),
            "behavior.opacity=0.8".to_owned(),
            "colors.theme=dracula".to_owned(),
            "colors.background=#112233".to_owned(),
            "terminal.term=xterm-ultty".to_owned(),
            "quick_terminal.size=50%".to_owned(),
            "font.features=[\"calt\", \"-liga\"]".to_owned(),
        ];

        let config = Config::load_with_options(Some(&path), &overrides).unwrap();
        assert_eq!(config.font.size, 20.5);
        assert!(!config.behavior.cursor_blink);
        assert!((config.behavior.opacity - 0.8).abs() < 1e-6);
        assert_eq!(config.colors.theme.as_deref(), Some("dracula"));
        assert_eq!(config.colors.background, RgbColor::new(0x11, 0x22, 0x33));
        assert_eq!(
            config.colors.foreground,
            RgbColor::from_hex("#f8f8f2").unwrap()
        );
        assert_eq!(config.terminal.term, "xterm-ultty");
        assert_eq!(config.quick_terminal.size, QuickTerminalSize::Percent(50));
        assert_eq!(config.font.features, vec!["calt", "-liga"]);
    }

    #[test]
    fn test_load_with_options_rejects_bad_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.toml");
        std::fs::write(&path, "").unwrap();

        for bad in [
            "no-equals",
            "=12",
            "font.=12",
            ".size=12",
            "bogus.key=1",
            "font=12",
        ] {
            let err = Config::load_with_options(Some(&path), &[bad.to_owned()]).unwrap_err();
            assert!(
                matches!(err, ConfigError::Override(_)),
                "expected Override error for {bad:?}, got {err:?}"
            );
        }

        let err = Config::load_with_options(Some(&path), &["font.size=not-a-number".to_owned()])
            .unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
    }

    #[test]
    fn test_behavior_scoped_pane_tokens_parsing() {
        let default_cfg: Config = toml::from_str("").unwrap();
        assert_eq!(
            default_cfg.behavior.scoped_pane_tokens,
            PaneTokenPolicy::Off
        );

        let read_cfg: Config =
            toml::from_str("[behavior]\nscoped_pane_tokens = \"read\"\n").unwrap();
        assert_eq!(read_cfg.behavior.scoped_pane_tokens, PaneTokenPolicy::Read);

        let rw_cfg: Config =
            toml::from_str("[behavior]\nscoped_pane_tokens = \"read-input\"\n").unwrap();
        assert_eq!(
            rw_cfg.behavior.scoped_pane_tokens,
            PaneTokenPolicy::ReadInput
        );

        assert_eq!(
            "off".parse::<PaneTokenPolicy>().unwrap(),
            PaneTokenPolicy::Off
        );
        assert_eq!(
            "read".parse::<PaneTokenPolicy>().unwrap(),
            PaneTokenPolicy::Read
        );
        assert_eq!(
            "read-input".parse::<PaneTokenPolicy>().unwrap(),
            PaneTokenPolicy::ReadInput
        );
        assert!("bogus".parse::<PaneTokenPolicy>().is_err());
    }
}
