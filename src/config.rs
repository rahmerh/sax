use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
#[derive(Default)]
pub struct Config {
    pub create_prefs: CreatePrefs,
    pub extract_prefs: ExtractPrefs,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct CreatePrefs {}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ExtractPrefs {
    pub strip_top_level_dir: bool,
    pub output_mode: OutputModes,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OutputModes {
    Auto,
    Prompt,
    Manual,
}

impl Default for ExtractPrefs {
    fn default() -> Self {
        Self {
            strip_top_level_dir: true,
            output_mode: OutputModes::Prompt,
        }
    }
}

impl Config {
    pub fn load_or_create() -> Result<Self> {
        let path = config_path(env::var_os("XDG_CONFIG_HOME"), env::var_os("HOME"))?;
        Self::load_or_create_at(&path)
    }

    /// Reads the config at `path`, or writes the defaults there and returns them when it's missing.
    fn load_or_create_at(path: &Path) -> Result<Self> {
        if !path.exists() {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create config directory {}", parent.display())
                })?;
            }

            let default_config = Config::default();
            fs::write(path, serde_yaml::to_string(&default_config)?)
                .with_context(|| format!("failed to write config {}", path.display()))?;
            return Ok(default_config);
        }

        let input = fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        serde_yaml::from_str(&input)
            .with_context(|| format!("invalid config YAML in {}", path.display()))
    }
}

fn config_path(xdg_config_home: Option<OsString>, home: Option<OsString>) -> Result<PathBuf> {
    if let Some(config_home) = xdg_config_home.filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(config_home).join("sax").join("config.yaml"));
    }

    let home = home.ok_or_else(|| {
        anyhow!("could not determine config directory: neither XDG_CONFIG_HOME nor HOME is set")
    })?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("sax")
        .join("config.yaml"))
}

#[cfg(test)]
mod tests {
    use kernal::prelude::*;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn config_path_should_use_xdg_config_home_when_set() {
        // Act
        let actual = config_path(Some("/xdg".into()), Some("/home/u".into())).unwrap();

        // Assert
        assert_that!(actual).is_equal_to(PathBuf::from("/xdg/sax/config.yaml"));
    }

    #[test]
    fn config_path_should_fall_back_to_home_when_xdg_config_home_is_empty() {
        // Act
        let actual = config_path(Some("".into()), Some("/home/u".into())).unwrap();

        // Assert
        assert_that!(actual).is_equal_to(PathBuf::from("/home/u/.config/sax/config.yaml"));
    }

    #[test]
    fn config_path_should_return_err_when_neither_variable_is_set() {
        // Act
        let actual = config_path(None, None);

        // Assert
        assert_that!(actual).is_err();
    }

    #[test]
    fn load_or_create_at_should_write_defaults_when_config_is_missing() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("sax/config.yaml");

        // Act
        let actual = Config::load_or_create_at(&path).unwrap();

        // Assert
        assert_that!(actual).is_equal_to(Config::default());
        let written: Config = serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_that!(written).is_equal_to(Config::default());
    }

    #[test]
    fn load_or_create_at_should_fill_missing_keys_with_defaults() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("config.yaml");
        fs::write(&path, "extract_prefs:\n  output_mode: auto\n").unwrap();

        // Act
        let actual = Config::load_or_create_at(&path).unwrap();

        // Assert
        assert_that!(actual.extract_prefs.output_mode).is_equal_to(OutputModes::Auto);
        assert_that!(actual.extract_prefs.strip_top_level_dir).is_true();
    }

    #[test]
    fn load_or_create_at_should_return_err_naming_the_file_when_yaml_is_invalid() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("config.yaml");
        fs::write(&path, "extract_prefs:\n  output_mode: sometimes\n").unwrap();

        // Act
        let actual = Config::load_or_create_at(&path);

        // Assert
        let message = format!("{:#}", actual.unwrap_err());
        assert_that!(message.as_str())
            .starts_with(format!("invalid config YAML in {}: ", path.display()).as_str())
            .contains("sometimes");
    }
}
