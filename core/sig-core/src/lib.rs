mod actor;
mod backup;
mod calls;
mod client;
mod download;
mod error;
mod events;
mod export;
mod files;
mod groups;
mod history;
mod link_preview;
pub mod logging;
mod net;
mod profile;
pub mod projection;
mod safety;
mod send;
mod stickers;
mod storage;
#[cfg(any(test, feature = "test-exit"))]
mod test_exit;
mod typing;

pub use calls::{
    AudioDevice, AudioDevices, CallEnd, CallPhase, GroupCall, GroupCallConnection, GroupCallEnd, GroupCallJoin,
    GroupCallMember, GroupCallPeek, GroupRingState,
};
pub use client::Client;
pub use error::CoreError;
pub use events::{ConnectionState, CoreEvent, EventListener};
pub use groups::{GroupChange, GroupInfo, GroupMember, GroupPreview, LinkAccess};
pub use history::HistoryStage;

/// Version of the Rust core, shown in the app's About panel.
pub fn core_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Signal's bubble colour presets, for the chat colour picker.
pub fn chat_color_presets() -> Vec<projection::ChatColor> {
    projection::chat_colors::presets()
}

/// Signal's wallpaper presets, for the picker.
pub fn wallpaper_presets() -> Vec<projection::ChatColor> {
    projection::chat_colors::wallpapers()
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_matches_cargo() {
        assert_eq!(super::core_version(), env!("CARGO_PKG_VERSION"));
    }
}
