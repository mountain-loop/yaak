use std::collections::HashMap;

use crate::client_db::{ClientDb, WriteDb};
use crate::error::Result;
use crate::models::{EditorKeymap, Settings, SettingsIden};
use crate::util::UpdateSource;

impl Settings {
    /// Honor either opt-out from when checks and downloads were separate settings.
    pub fn automatic_updates_enabled(&self) -> bool {
        self.autoupdate && self.auto_download_updates
    }
}

impl<'a> ClientDb<'a> {
    /// The settings row, or the defaults if it has not been written yet.
    /// [`WriteDb::ensure_settings`] persists it at startup.
    pub fn get_settings(&self) -> Settings {
        self.find_optional::<Settings>(SettingsIden::Id, "default").unwrap_or_else(default_settings)
    }
}

impl<'a> WriteDb<'a> {
    /// Create the settings row if it does not exist.
    pub fn ensure_settings(&self) -> Result<Settings> {
        if let Some(s) = self.find_optional::<Settings>(SettingsIden::Id, "default") {
            return Ok(s);
        }
        self.upsert(&default_settings(), &UpdateSource::Background)
    }

    pub fn upsert_settings(&self, settings: &Settings, source: &UpdateSource) -> Result<Settings> {
        self.upsert(settings, source)
    }
}

fn default_settings() -> Settings {
    Settings {
        model: "settings".to_string(),
        id: "default".to_string(),
        created_at: Default::default(),
        updated_at: Default::default(),

        appearance: "system".to_string(),
        client_certificates: Vec::new(),
        editor_font_size: 12,
        editor_font: None,
        editor_keymap: EditorKeymap::Default,
        editor_soft_wrap: true,
        interface_font_size: 14,
        interface_scale: 1.0,
        interface_font: None,
        hide_window_controls: false,
        use_native_titlebar: false,
        open_workspace_new_window: None,
        proxy: None,
        theme_dark: "yaak-dark".to_string(),
        theme_light: "yaak-light".to_string(),
        update_channel: "stable".to_string(),
        autoupdate: true,
        colored_methods: false,
        hide_license_badge: false,
        prompt_feedback: true,
        mcp_server_enabled: false,
        auto_download_updates: true,
        check_notifications: true,
        hotkeys: HashMap::new(),
    }
}

#[test]
fn automatic_updates_respect_both_stored_preferences() {
    let (db, _blobs, _rx) = crate::init_in_memory().unwrap();
    let mut settings = db.connect().get_settings();
    assert!(settings.automatic_updates_enabled());

    for (checks, downloads, automatic) in [
        (true, false, false),
        (false, true, false),
        (false, false, false),
        (true, true, true),
    ] {
        settings.autoupdate = checks;
        settings.auto_download_updates = downloads;
        db.with_tx(|tx| tx.upsert_settings(&settings, &UpdateSource::Background)).unwrap();
        let stored = db.connect().get_settings();
        assert_eq!(stored.automatic_updates_enabled(), automatic);
    }
}
