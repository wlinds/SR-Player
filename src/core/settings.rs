// Settings Persistence Module
//
// Handles saving and loading user settings to/from disk.
// Uses a JSON file in the user's config directory for cross-platform support.

use crate::localization::Language;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// Top left corner of the window. See window_state.rs for the units.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowPosition {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowGeometry {
    pub width: f32,
    pub height: f32,
    pub position: Option<WindowPosition>,
    #[serde(default)]
    pub maximized: bool,
}

/// Data structure for storing user settings
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub language: Language,
    /// Keep background channels streaming for instant switching (uses more bandwidth)
    #[serde(default = "default_true")]
    pub keep_channels_alive: bool,
    /// Window size and position from the last session
    #[serde(default)]
    pub window: Option<WindowGeometry>,
}

fn default_true() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: Language::default(), // Swedish
            keep_channels_alive: true,
            window: None,
        }
    }
}

impl Settings {
    /// Get the path to the settings file
    fn get_settings_path() -> Option<PathBuf> {
        dirs::config_dir().map(|mut path| {
            path.push("sr-player");
            path.push("settings.json");
            path
        })
    }

    /// Load settings from disk
    pub fn load() -> Self {
        let Some(path) = Self::get_settings_path() else {
            eprintln!("Could not determine config directory");
            return Self::default();
        };

        if !path.exists() {
            return Self::default();
        }

        match fs::read_to_string(&path) {
            Ok(contents) => match serde_json::from_str(&contents) {
                Ok(settings) => {
                    println!("Loaded settings from {:?}", path);
                    settings
                }
                Err(e) => {
                    eprintln!("Failed to parse settings file: {}", e);
                    Self::default()
                }
            },
            Err(e) => {
                eprintln!("Failed to read settings file: {}", e);
                Self::default()
            }
        }
    }

    /// Save settings to disk
    pub fn save(&self) -> Result<(), String> {
        let Some(path) = Self::get_settings_path() else {
            return Err("Could not determine config directory".to_string());
        };

        // Create parent directory if it doesn't exist
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create config directory: {}", e))?;
            }
        }

        // Serialize and write
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize settings: {}", e))?;

        fs::write(&path, json).map_err(|e| format!("Failed to write settings file: {}", e))?;

        println!("Saved settings to {:?}", path);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_settings_saved_before_window_was_added() {
        let old = serde_json::to_string(&serde_json::json!({
            "language": Language::English,
            "keep_channels_alive": false
        }))
        .unwrap();
        let settings: Settings = serde_json::from_str(&old).unwrap();
        assert!(!settings.keep_channels_alive);
        assert_eq!(settings.window, None);
    }
}
