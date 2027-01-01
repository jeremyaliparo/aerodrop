use gpui::SpringConfig;

/// Crisp toggles, segmented indicators, and button presses — zero overshoot lag.
pub const SNAPPY: SpringConfig = SpringConfig::new(480.0, 32.0, 1.0);

/// Popovers, modals, drop zone morphs, and toast overlays.
#[allow(dead_code)]
pub const SPATIAL: SpringConfig = SpringConfig::new(340.0, 28.0, 1.0);

/// Fluid interpolation for live transfer progress bars.
pub const FLUID: SpringConfig = SpringConfig::new(180.0, 24.0, 1.0);
