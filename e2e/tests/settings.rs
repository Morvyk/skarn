//! Settings changes exercised through a real isolated headless compositor.
use skarn_e2e::*;

scenario! {
    /// Display dimming includes the final scene, while a native still stays undimmed.
    fn settings_software_brightness_preserves_capture() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().no_outputs().output("TEST", 1024, 768, 60)
            .config("[outputs.TEST]\nbrightness = 0.5\n")
            .start()?;
        let _client = s.solid_window("brightness", [200, 120, 60]);
        let window = s.wait_window(|w| w.app_id == "brightness" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let output = &s.ipc().outputs()[0];
        assert_eq!(output.brightness, 0.5);
        let x = window.geometry.x + window.geometry.width / 2;
        let y = window.geometry.y + window.geometry.height / 2;
        let display = s.readback("TEST", Some(LogicalRect::new(x, y, 1, 1)));
        let dim = |v: f64| ((v / 255.0).powf(2.2) * 0.5).powf(1.0 / 2.2) * 255.0;
        assert!(display.pixel(0, 0).near(Rgb(dim(200.0).round() as u8, dim(120.0).round() as u8, dim(60.0).round() as u8), 2), "{}", display.describe());
        let capture = s.still("TEST");
        assert!(capture.pixel(x as u32, y as u32).near(Rgb(200, 120, 60), 1));
        Ok(())
    }
}
