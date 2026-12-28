use crate::ipc::Connection as SwayConnection;
use crate::InputHandler;
use gio::{prelude::SettingsExtManual, Settings};
use log::{info, warn};
use std::error::Error;

/// Hands GNOME's text scaling factor (Large Text) to sway, which scales its
/// title and bar fonts by it, as i3 and i3bar do in the X11 session through
/// Xft.dpi.
pub struct TextScalingHandler {
    settings: Settings,
    sway_connection: SwayConnection,
}

impl TextScalingHandler {
    pub fn new() -> TextScalingHandler {
        TextScalingHandler {
            settings: Settings::new("org.gnome.desktop.interface"),
            sway_connection: SwayConnection::new().unwrap(),
        }
    }

    fn apply_text_scaling(&mut self) -> Result<(), Box<dyn Error>> {
        let factor: f64 = self.settings().get("text-scaling-factor");
        let cmd = font_scale_command(factor);
        info!("{cmd}");
        let outcome = self.sway_connection().run_command(&cmd)?;
        // A sway without the font_scale command refuses it. At 1 there is
        // nothing to scale, so only a factor that would change something is
        // worth a warning.
        if let Some(Err(e)) = outcome.into_iter().next() {
            if factor != 1.0 {
                warn!("sway did not scale its title and bar fonts: {e}");
            }
        }
        Ok(())
    }
}

/// sway's command for a text scaling factor. Rust writes the number with a
/// full stop in every locale, as sway reads it.
fn font_scale_command(factor: f64) -> String {
    format!("font_scale {factor}")
}

impl InputHandler for TextScalingHandler {
    fn apply_changes(&mut self, key: &str) -> Result<(), Box<dyn Error>> {
        if key == "text-scaling-factor" {
            info!("org.gnome.desktop.interface -> Key: {key} changed");
            self.apply_text_scaling()?;
        }
        Ok(())
    }
    fn settings(&self) -> &Settings {
        &self.settings
    }
    fn sway_connection(&mut self) -> &mut SwayConnection {
        &mut self.sway_connection
    }
    fn apply_all(&mut self) -> Result<(), Box<dyn Error>> {
        self.apply_text_scaling()
    }
}

unsafe impl Send for TextScalingHandler {}

#[cfg(test)]
mod tests {
    use super::font_scale_command;

    #[test]
    fn factor_maps_to_font_scale() {
        assert_eq!(font_scale_command(1.0), "font_scale 1");
        assert_eq!(font_scale_command(1.25), "font_scale 1.25");
        assert_eq!(font_scale_command(0.5), "font_scale 0.5");
        assert_eq!(font_scale_command(1.1), "font_scale 1.1");
    }
}
