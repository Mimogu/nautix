use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// A non-rebindable shortcut handled directly by the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixedShortcut {
    pub chord: KeyChord,
    pub label: &'static str,
}

/// Reason a proposed chord cannot be silently assigned to a configurable action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutConflict {
    /// Another configurable action is already bound to the chord.
    Action(ShortcutAction),
    /// A fixed application shortcut owns the chord.
    Fixed {
        chord: KeyChord,
        label: &'static str,
    },
}

impl ShortcutConflict {
    pub fn description(&self) -> String {
        match self {
            Self::Action(action) => action.label().to_owned(),
            Self::Fixed { label, .. } => format!("{label} (fixed shortcut)"),
        }
    }
}

/// Fixed application shortcuts in `app.rs::handle_shortcuts` that custom bindings must not
/// silently shadow.
pub const FIXED_APP_CHORDS: &[FixedShortcut] = &[
    // Clipboard & selection
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::C),
        label: "Copy",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::C),
        label: "Copy Path",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::X),
        label: "Cut",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::V),
        label: "Paste",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::V),
        label: "Paste as Symlink",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Z),
        label: "Undo",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Y),
        label: "Redo",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::Z),
        label: "Redo",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::A),
        label: "Select All",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::A),
        label: "Deselect All",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Space),
        label: "Toggle Select Current",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::I),
        label: "Invert Selection",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::S),
        label: "Select by Pattern",
    },
    // File & tool fixed shortcuts
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::H),
        label: "Properties + Checksums",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::D),
        label: "Bookmark Folder",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Q),
        label: "Quit",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::L),
        label: "Edit Location Bar",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::D),
        label: "Edit Location Bar",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::F6),
        label: "Edit Location Bar",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::N),
        label: "New Folder (alias)",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::F8),
        label: "Move to Trash (alias)",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::F9),
        label: "Toggle Sidebar (alias)",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::F11),
        label: "Toggle Preview (alias)",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::K),
        label: "Command Palette (alias)",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::K),
        label: "Image Tools",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::E),
        label: "Compress Selection",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::E),
        label: "Extract Archive",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::G),
        label: "Compare Files (Diff)",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::O),
        label: "Open With",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::M),
        label: "Create Symlink",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::R),
        label: "Refresh Folder (alias)",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::R),
        label: "Hard Refresh",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::Period),
        label: "Toggle Hidden Files (alias)",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::Slash),
        label: "Quick Filter (alias)",
    },
    // View modes, zoom, tabs & navigation
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Num1),
        label: "List View",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Num2),
        label: "Grid View",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Num3),
        label: "Compact View",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Num4),
        label: "Toggle Disk Usage (alias)",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::F4),
        label: "Close Tab (alias)",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Tab),
        label: "Next Tab",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::Tab),
        label: "Previous Tab",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::PageDown),
        label: "Next Tab",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::PageUp),
        label: "Previous Tab",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::ArrowLeft),
        label: "Move Tab Left",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::ArrowRight),
        label: "Move Tab Right",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::Num1),
        label: "Jump to Tab 1",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::Num2),
        label: "Jump to Tab 2",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::Num3),
        label: "Jump to Tab 3",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::Num4),
        label: "Jump to Tab 4",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::Num5),
        label: "Jump to Tab 5",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::Num6),
        label: "Jump to Tab 6",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::Num7),
        label: "Jump to Tab 7",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::Num8),
        label: "Jump to Tab 8",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::Num9),
        label: "Jump to Tab 9",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Plus),
        label: "Zoom In",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::Plus),
        label: "Zoom In",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Equals),
        label: "Zoom In",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::Equals),
        label: "Zoom In",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Minus),
        label: "Zoom Out",
    },
    FixedShortcut {
        chord: KeyChord::new(true, true, false, egui::Key::Minus),
        label: "Zoom Out",
    },
    FixedShortcut {
        chord: KeyChord::new(true, false, false, egui::Key::Num0),
        label: "Reset Zoom",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::ArrowLeft),
        label: "Navigate Back",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::ArrowRight),
        label: "Navigate Forward",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::ArrowUp),
        label: "Parent Folder",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::Backspace),
        label: "Parent Folder",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::Home),
        label: "Go Home",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::Enter),
        label: "Open Selected",
    },
    FixedShortcut {
        chord: KeyChord::new(false, true, false, egui::Key::Enter),
        label: "Open in New Tab",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, true, egui::Key::ArrowDown),
        label: "Open Selected",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::ArrowUp),
        label: "Move Selection Up",
    },
    FixedShortcut {
        chord: KeyChord::new(false, true, false, egui::Key::ArrowUp),
        label: "Extend Selection Up",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::ArrowDown),
        label: "Move Selection Down",
    },
    FixedShortcut {
        chord: KeyChord::new(false, true, false, egui::Key::ArrowDown),
        label: "Extend Selection Down",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::ArrowLeft),
        label: "Move Selection Left",
    },
    FixedShortcut {
        chord: KeyChord::new(false, true, false, egui::Key::ArrowLeft),
        label: "Extend Selection Left",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::ArrowRight),
        label: "Move Selection Right",
    },
    FixedShortcut {
        chord: KeyChord::new(false, true, false, egui::Key::ArrowRight),
        label: "Extend Selection Right",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::Home),
        label: "First Item",
    },
    FixedShortcut {
        chord: KeyChord::new(false, true, false, egui::Key::Home),
        label: "Extend Selection to First",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::End),
        label: "Last Item",
    },
    FixedShortcut {
        chord: KeyChord::new(false, true, false, egui::Key::End),
        label: "Extend Selection to Last",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::PageUp),
        label: "Page Up",
    },
    FixedShortcut {
        chord: KeyChord::new(false, true, false, egui::Key::PageUp),
        label: "Extend Selection Page Up",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::PageDown),
        label: "Page Down",
    },
    FixedShortcut {
        chord: KeyChord::new(false, true, false, egui::Key::PageDown),
        label: "Extend Selection Page Down",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::Tab),
        label: "Switch Split Pane",
    },
    FixedShortcut {
        chord: KeyChord::new(false, false, false, egui::Key::Escape),
        label: "Cancel / Dismiss",
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShortcutAction {
    NewTab,
    CloseTab,
    ReopenTab,
    NewFolder,
    NewFile,
    Duplicate,
    Rename,
    Trash,
    PermanentDelete,
    Properties,
    QuickLook,
    ToggleSelectionMode,
    SplitView,
    CommandPalette,
    Search,
    Filter,
    ToggleHidden,
    ToggleSidebar,
    ToggleFoldersPanel,
    TogglePreview,
    ToggleDiskUsage,
    ToggleTerminalPanel,
    CommandDrawer,
    OpenTerminal,
    SyncOtherPane,
    CopyToOtherPane,
    MoveToOtherPane,
    UnselectPattern,
    AdjustViewStyle,
    DuplicateFinder,
    Settings,
    ShortcutsHelp,
    CycleTheme,
    PinCurrentTab,
    ConnectServer,
    NewWindow,
    Refresh,
}

impl ShortcutAction {
    pub const ALL: [ShortcutAction; 37] = [
        Self::NewTab,
        Self::CloseTab,
        Self::ReopenTab,
        Self::NewFolder,
        Self::NewFile,
        Self::Duplicate,
        Self::Rename,
        Self::Trash,
        Self::PermanentDelete,
        Self::Properties,
        Self::QuickLook,
        Self::ToggleSelectionMode,
        Self::SplitView,
        Self::SyncOtherPane,
        Self::CopyToOtherPane,
        Self::MoveToOtherPane,
        Self::CommandPalette,
        Self::Search,
        Self::Filter,
        Self::UnselectPattern,
        Self::ToggleHidden,
        Self::ToggleSidebar,
        Self::ToggleFoldersPanel,
        Self::TogglePreview,
        Self::ToggleDiskUsage,
        Self::AdjustViewStyle,
        Self::ToggleTerminalPanel,
        Self::CommandDrawer,
        Self::OpenTerminal,
        Self::DuplicateFinder,
        Self::Settings,
        Self::ShortcutsHelp,
        Self::CycleTheme,
        Self::PinCurrentTab,
        Self::ConnectServer,
        Self::NewWindow,
        Self::Refresh,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::NewTab => "new_tab",
            Self::CloseTab => "close_tab",
            Self::ReopenTab => "reopen_tab",
            Self::NewFolder => "new_folder",
            Self::NewFile => "new_file",
            Self::Duplicate => "duplicate",
            Self::Rename => "rename",
            Self::Trash => "trash",
            Self::PermanentDelete => "permanent_delete",
            Self::Properties => "properties",
            Self::QuickLook => "quick_look",
            Self::ToggleSelectionMode => "toggle_selection_mode",
            Self::SplitView => "split_view",
            Self::SyncOtherPane => "sync_other_pane",
            Self::CopyToOtherPane => "copy_to_other_pane",
            Self::MoveToOtherPane => "move_to_other_pane",
            Self::CommandPalette => "command_palette",
            Self::Search => "search",
            Self::Filter => "filter",
            Self::UnselectPattern => "unselect_pattern",
            Self::ToggleHidden => "toggle_hidden",
            Self::ToggleSidebar => "toggle_sidebar",
            Self::ToggleFoldersPanel => "toggle_folders_panel",
            Self::TogglePreview => "toggle_preview",
            Self::ToggleDiskUsage => "toggle_disk_usage",
            Self::AdjustViewStyle => "adjust_view_style",
            Self::ToggleTerminalPanel => "toggle_terminal_panel",
            Self::CommandDrawer => "command_drawer",
            Self::OpenTerminal => "open_terminal",
            Self::DuplicateFinder => "duplicate_finder",
            Self::Settings => "settings",
            Self::ShortcutsHelp => "shortcuts_help",
            Self::CycleTheme => "cycle_theme",
            Self::PinCurrentTab => "pin_current_tab",
            Self::ConnectServer => "connect_server",
            Self::NewWindow => "new_window",
            Self::Refresh => "refresh",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "new_tab" => Some(Self::NewTab),
            "close_tab" => Some(Self::CloseTab),
            "reopen_tab" => Some(Self::ReopenTab),
            "new_folder" => Some(Self::NewFolder),
            "new_file" => Some(Self::NewFile),
            "duplicate" => Some(Self::Duplicate),
            "rename" => Some(Self::Rename),
            "trash" => Some(Self::Trash),
            "permanent_delete" => Some(Self::PermanentDelete),
            "properties" => Some(Self::Properties),
            "quick_look" => Some(Self::QuickLook),
            "toggle_selection_mode" => Some(Self::ToggleSelectionMode),
            "split_view" => Some(Self::SplitView),
            "sync_other_pane" => Some(Self::SyncOtherPane),
            "copy_to_other_pane" => Some(Self::CopyToOtherPane),
            "move_to_other_pane" => Some(Self::MoveToOtherPane),
            "command_palette" => Some(Self::CommandPalette),
            "search" => Some(Self::Search),
            "filter" => Some(Self::Filter),
            "unselect_pattern" => Some(Self::UnselectPattern),
            "toggle_hidden" => Some(Self::ToggleHidden),
            "toggle_sidebar" => Some(Self::ToggleSidebar),
            "toggle_folders_panel" => Some(Self::ToggleFoldersPanel),
            "toggle_preview" => Some(Self::TogglePreview),
            "toggle_disk_usage" => Some(Self::ToggleDiskUsage),
            "adjust_view_style" => Some(Self::AdjustViewStyle),
            "toggle_terminal_panel" => Some(Self::ToggleTerminalPanel),
            "command_drawer" => Some(Self::CommandDrawer),
            "open_terminal" => Some(Self::OpenTerminal),
            "duplicate_finder" => Some(Self::DuplicateFinder),
            "settings" => Some(Self::Settings),
            "shortcuts_help" => Some(Self::ShortcutsHelp),
            "cycle_theme" => Some(Self::CycleTheme),
            "pin_current_tab" => Some(Self::PinCurrentTab),
            "connect_server" => Some(Self::ConnectServer),
            "new_window" => Some(Self::NewWindow),
            "refresh" => Some(Self::Refresh),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NewTab => "New Tab",
            Self::CloseTab => "Close Tab",
            Self::ReopenTab => "Reopen Closed Tab",
            Self::NewFolder => "New Folder",
            Self::NewFile => "New File",
            Self::Duplicate => "Duplicate Selection",
            Self::Rename => "Rename",
            Self::Trash => "Move to Trash",
            Self::PermanentDelete => "Delete Permanently",
            Self::Properties => "Properties",
            Self::QuickLook => "Quick Look",
            Self::ToggleSelectionMode => "Toggle Selection Mode",
            Self::SplitView => "Toggle Split View",
            Self::SyncOtherPane => "Sync Other Pane",
            Self::CopyToOtherPane => "Copy to Other Pane",
            Self::MoveToOtherPane => "Move to Other Pane",
            Self::CommandPalette => "Command Palette",
            Self::Search => "Recursive Search",
            Self::Filter => "Quick Filter",
            Self::UnselectPattern => "Unselect by Pattern",
            Self::ToggleHidden => "Toggle Hidden Files",
            Self::ToggleSidebar => "Toggle Sidebar",
            Self::ToggleFoldersPanel => "Toggle Folders Panel",
            Self::TogglePreview => "Toggle Preview Pane",
            Self::ToggleDiskUsage => "Toggle Disk Usage Mode",
            Self::AdjustViewStyle => "Adjust View Display Style",
            Self::ToggleTerminalPanel => "Toggle Embedded Terminal",
            Self::CommandDrawer => "Toggle Command Drawer",
            Self::OpenTerminal => "Open External Terminal Here",
            Self::DuplicateFinder => "Find Duplicate Files",
            Self::Settings => "Open Settings",
            Self::ShortcutsHelp => "Keyboard Shortcuts Help",
            Self::CycleTheme => "Cycle Theme",
            Self::PinCurrentTab => "Pin / Unpin Current Tab",
            Self::ConnectServer => "Connect to Server",
            Self::NewWindow => "Open in New Window",
            Self::Refresh => "Refresh Folder",
        }
    }

    pub fn category(self) -> &'static str {
        match self {
            Self::NewTab
            | Self::CloseTab
            | Self::ReopenTab
            | Self::PinCurrentTab
            | Self::NewWindow => "Tabs & Windows",
            Self::NewFolder
            | Self::NewFile
            | Self::Duplicate
            | Self::Rename
            | Self::Trash
            | Self::PermanentDelete
            | Self::CopyToOtherPane
            | Self::MoveToOtherPane
            | Self::Properties => "File Operations",
            Self::QuickLook
            | Self::ToggleSelectionMode
            | Self::SplitView
            | Self::SyncOtherPane
            | Self::ToggleHidden
            | Self::ToggleSidebar
            | Self::ToggleFoldersPanel
            | Self::TogglePreview
            | Self::ToggleDiskUsage
            | Self::AdjustViewStyle
            | Self::CycleTheme
            | Self::Refresh => "View",
            Self::CommandPalette
            | Self::Search
            | Self::Filter
            | Self::UnselectPattern
            | Self::ToggleTerminalPanel
            | Self::CommandDrawer
            | Self::OpenTerminal
            | Self::DuplicateFinder
            | Self::ConnectServer
            | Self::Settings
            | Self::ShortcutsHelp => "Tools & Navigation",
        }
    }

    pub fn default_chord(self) -> KeyChord {
        match self {
            Self::NewTab => KeyChord::new(true, false, false, egui::Key::T),
            Self::CloseTab => KeyChord::new(true, false, false, egui::Key::W),
            Self::ReopenTab => KeyChord::new(true, true, false, egui::Key::T),
            Self::NewFolder => KeyChord::new(true, false, false, egui::Key::N),
            Self::NewFile => KeyChord::new(true, false, true, egui::Key::N),
            Self::Duplicate => KeyChord::new(true, true, false, egui::Key::D),
            Self::Rename => KeyChord::new(false, false, false, egui::Key::F2),
            Self::Trash => KeyChord::new(false, false, false, egui::Key::Delete),
            Self::PermanentDelete => KeyChord::new(false, true, false, egui::Key::Delete),
            Self::Properties => KeyChord::new(false, false, true, egui::Key::Enter),
            Self::QuickLook => KeyChord::new(false, true, false, egui::Key::Space),
            Self::ToggleSelectionMode => KeyChord::new(false, false, false, egui::Key::Space),
            Self::SplitView => KeyChord::new(false, false, false, egui::Key::F3),
            Self::SyncOtherPane => KeyChord::new(true, true, false, egui::Key::Y),
            Self::CopyToOtherPane => KeyChord::new(false, true, false, egui::Key::F5),
            Self::MoveToOtherPane => KeyChord::new(false, true, false, egui::Key::F6),
            Self::CommandPalette => KeyChord::new(true, true, false, egui::Key::P),
            Self::Search => KeyChord::new(true, true, false, egui::Key::F),
            Self::Filter => KeyChord::new(true, false, false, egui::Key::F),
            Self::UnselectPattern => KeyChord::new(true, true, false, egui::Key::S),
            Self::ToggleHidden => KeyChord::new(true, false, false, egui::Key::H),
            Self::ToggleSidebar => KeyChord::new(true, false, false, egui::Key::B),
            Self::ToggleFoldersPanel => KeyChord::new(false, false, false, egui::Key::F7),
            Self::TogglePreview => KeyChord::new(true, false, false, egui::Key::P),
            Self::ToggleDiskUsage => KeyChord::new(true, false, false, egui::Key::U),
            Self::AdjustViewStyle => KeyChord::new(true, false, true, egui::Key::V),
            Self::ToggleTerminalPanel => KeyChord::new(false, false, false, egui::Key::F4),
            Self::CommandDrawer => KeyChord::new(true, false, false, egui::Key::Backtick),
            Self::OpenTerminal => KeyChord::new(false, true, false, egui::Key::F4),
            Self::DuplicateFinder => KeyChord::new(true, true, false, egui::Key::U),
            Self::Settings => KeyChord::new(true, false, false, egui::Key::Comma),
            Self::ShortcutsHelp => KeyChord::new(false, false, false, egui::Key::F1),
            Self::CycleTheme => KeyChord::new(true, true, false, egui::Key::L),
            Self::PinCurrentTab => KeyChord::new(true, false, true, egui::Key::P),
            Self::ConnectServer => KeyChord::new(true, false, false, egui::Key::J),
            Self::NewWindow => KeyChord::new(true, true, false, egui::Key::W),
            Self::Refresh => KeyChord::new(false, false, false, egui::Key::F5),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyChord {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub key: egui::Key,
}

impl KeyChord {
    pub const fn new(ctrl: bool, shift: bool, alt: bool, key: egui::Key) -> Self {
        Self {
            ctrl,
            shift,
            alt,
            key,
        }
    }

    pub fn format_label(&self) -> String {
        let mut parts = Vec::with_capacity(4);
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.alt {
            parts.push("Alt");
        }
        parts.push(key_to_name(self.key));
        parts.join("+")
    }

    pub fn parse_chord(s: &str) -> Option<Self> {
        let mut ctrl = false;
        let mut shift = false;
        let mut alt = false;
        let mut key: Option<egui::Key> = None;

        for raw in s.split('+') {
            let tok = raw.trim();
            if tok.is_empty() {
                continue;
            }
            match tok.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "shift" => shift = true,
                "alt" => alt = true,
                _ => {
                    key = parse_key_name(tok);
                }
            }
        }

        key.map(|k| Self {
            ctrl,
            shift,
            alt,
            key: k,
        })
    }

    pub fn matches(&self, i: &egui::InputState) -> bool {
        i.modifiers.ctrl == self.ctrl
            && i.modifiers.shift == self.shift
            && i.modifiers.alt == self.alt
            && i.key_pressed(self.key)
    }

    /// Captures the first newly pressed non-modifier key with its active modifiers for live rebinding.
    pub fn capture_pressed(i: &egui::InputState) -> Option<Self> {
        for ev in &i.events {
            if let egui::Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } = ev
                && !is_bare_modifier_key(*key)
            {
                return Some(Self {
                    ctrl: modifiers.ctrl,
                    shift: modifiers.shift,
                    alt: modifiers.alt,
                    key: *key,
                });
            }
        }
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutStore {
    overrides: HashMap<ShortcutAction, KeyChord>,
    formatted_cache: [String; ShortcutAction::ALL.len()],
    /// Populated when an existing shortcuts file could not be loaded (unreadable / invalid UTF-8)
    /// so subsequent `save_to` calls to the same path refuse to silently wipe the file.
    load_error: Option<(PathBuf, String)>,
}

impl Default for ShortcutStore {
    fn default() -> Self {
        let formatted_cache = std::array::from_fn(|idx| {
            ShortcutAction::ALL[idx].default_chord().format_label()
        });
        Self {
            overrides: HashMap::new(),
            formatted_cache,
            load_error: None,
        }
    }
}

impl ShortcutStore {
    fn action_index(action: ShortcutAction) -> usize {
        ShortcutAction::ALL
            .iter()
            .position(|&a| a == action)
            .unwrap_or(0)
    }

    fn update_cached_label(&mut self, action: ShortcutAction) {
        let idx = Self::action_index(action);
        self.formatted_cache[idx] = self.chord(action).format_label();
    }

    /// Returns the cached formatted shortcut label (e.g. `"Ctrl+H"`) with zero per-frame allocation.
    pub fn label(&self, action: ShortcutAction) -> &str {
        &self.formatted_cache[Self::action_index(action)]
    }

    pub fn default_path() -> Option<PathBuf> {
        crate::fs_ops::app_config_dir().map(|dir| dir.join("shortcuts.ini"))
    }

    #[cfg(test)]
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_ref().map(|(_, msg)| msg.as_str())
    }

    pub fn try_load_from(path: &Path) -> Result<Self, String> {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(format!(
                    "Failed to read shortcuts file {}: {e}",
                    path.display()
                ));
            }
        };
        let content = std::str::from_utf8(&bytes).map_err(|e| {
            format!(
                "Shortcuts file {} contains invalid UTF-8: {e}",
                path.display()
            )
        })?;
        Ok(Self::parse_ini(content))
    }

    pub fn load_from(path: &Path) -> Self {
        match Self::try_load_from(path) {
            Ok(store) => store,
            Err(err) => Self {
                load_error: Some((path.to_path_buf(), err)),
                ..Self::default()
            },
        }
    }

    fn parse_ini(content: &str) -> Self {

        // Parse overrides first (last value per action wins), rejecting fixed-chord collisions.
        let mut parsed: Vec<(ShortcutAction, KeyChord)> = Vec::new();
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=')
                && let Some(action) = ShortcutAction::from_key(k)
                && let Some(chord) = KeyChord::parse_chord(v)
            {
                if Self::fixed_conflict(chord).is_some() {
                    continue;
                }
                if let Some(slot) = parsed.iter_mut().find(|(a, _)| *a == action) {
                    slot.1 = chord;
                } else {
                    parsed.push((action, chord));
                }
            }
        }

        // Iteratively discard any override that collides with an active default or an earlier
        // override, while preserving valid mutual swaps saved by `set_or_swap`.
        loop {
            let mut candidate = Self::default();
            for &(action, chord) in &parsed {
                candidate.set(action, chord);
            }

            let mut used: HashMap<KeyChord, ShortcutAction> = HashMap::new();
            // Defaults of non-overridden actions always hold priority over colliding overrides.
            for action in ShortcutAction::ALL {
                if !parsed.iter().any(|(a, _)| *a == action) {
                    used.insert(action.default_chord(), action);
                }
            }

            let mut dropped_any = false;
            let mut next_parsed = Vec::with_capacity(parsed.len());
            for (action, chord) in parsed {
                if let Some(&owner) = used.get(&chord)
                    && owner != action
                {
                    dropped_any = true;
                    continue;
                }
                used.insert(chord, action);
                next_parsed.push((action, chord));
            }
            parsed = next_parsed;
            if !dropped_any {
                return candidate;
            }
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some((ref failed_path, ref reason)) = self.load_error
            && failed_path == path
        {
            return Err(format!(
                "Refusing to overwrite {}: previous load failed ({reason})",
                path.display()
            ));
        }
        let mut out = String::from("# nautix custom keyboard shortcuts\n[shortcuts]\n");
        for action in ShortcutAction::ALL {
            if let Some(chord) = self.overrides.get(&action) {
                out.push_str(action.key());
                out.push('=');
                out.push_str(&chord.format_label());
                out.push('\n');
            }
        }

        crate::fs_ops::atomic_write_file(path, out.as_bytes())
            .map_err(|e| format!("Failed to write shortcuts file {}: {e}", path.display()))
    }

    pub fn chord(&self, action: ShortcutAction) -> KeyChord {
        self.overrides
            .get(&action)
            .copied()
            .unwrap_or_else(|| action.default_chord())
    }

    /// Returns the fixed application shortcut using `chord`, if any.
    fn fixed_conflict(chord: KeyChord) -> Option<FixedShortcut> {
        FIXED_APP_CHORDS.iter().copied().find(|f| f.chord == chord)
    }

    /// Returns the first configurable action (excluding `exclude`) currently mapped to `chord`.
    fn action_using_chord(
        &self,
        chord: KeyChord,
        exclude: Option<ShortcutAction>,
    ) -> Option<ShortcutAction> {
        ShortcutAction::ALL
            .into_iter()
            .find(|&act| Some(act) != exclude && self.chord(act) == chord)
    }

    /// Detects whether binding `target` to `chord` collides with another configurable action
    /// or with a fixed application chord.
    pub fn find_conflict(
        &self,
        target: ShortcutAction,
        chord: KeyChord,
    ) -> Option<ShortcutConflict> {
        if let Some(other) = self.action_using_chord(chord, Some(target)) {
            return Some(ShortcutConflict::Action(other));
        }
        if let Some(fixed) = Self::fixed_conflict(chord) {
            return Some(ShortcutConflict::Fixed {
                chord: fixed.chord,
                label: fixed.label,
            });
        }
        None
    }

    /// Scans the entire store and reports every active collision.
    #[cfg(test)]
    fn all_conflicts(&self) -> Vec<(ShortcutAction, KeyChord, ShortcutConflict)> {
        let mut found = Vec::new();
        for action in ShortcutAction::ALL {
            let chord = self.chord(action);
            if let Some(conflict) = self.find_conflict(action, chord) {
                found.push((action, chord, conflict));
            }
        }
        found
    }

    pub fn set(&mut self, action: ShortcutAction, chord: KeyChord) {
        if chord == action.default_chord() {
            self.overrides.remove(&action);
        } else {
            self.overrides.insert(action, chord);
        }
        self.update_cached_label(action);
    }

    /// Assigns `chord` to `action` only if it does not collide with another configurable action
    /// or a fixed application chord. Leaves the store unchanged on `Err`.
    pub fn try_set(
        &mut self,
        action: ShortcutAction,
        chord: KeyChord,
    ) -> Result<(), ShortcutConflict> {
        if let Some(conflict) = self.find_conflict(action, chord) {
            return Err(conflict);
        }
        self.set(action, chord);
        Ok(())
    }

    /// Assigns `chord` to `action`, swapping chords with another configurable action if needed.
    /// Rejects collisions against fixed application chords without mutating the store.
    /// Returns `Ok(Some(swapped_action))` when a swap occurred, or `Ok(None)` when assigned directly.
    pub fn set_or_swap(
        &mut self,
        action: ShortcutAction,
        chord: KeyChord,
    ) -> Result<Option<ShortcutAction>, FixedShortcut> {
        if let Some(fixed) = Self::fixed_conflict(chord) {
            return Err(fixed);
        }
        let previous = self.chord(action);
        let swapped = self.action_using_chord(chord, Some(action));
        if let Some(other) = swapped {
            self.set(other, previous);
        }
        self.set(action, chord);
        Ok(swapped)
    }

    /// Resets a single action to its default chord unless another action currently holds that
    /// default chord. Returns `Ok(true)` if customized and reset, `Ok(false)` if already default.
    pub fn try_reset(&mut self, action: ShortcutAction) -> Result<bool, ShortcutConflict> {
        if !self.is_customized(action) {
            return Ok(false);
        }
        let default = action.default_chord();
        if let Some(conflict) = self.find_conflict(action, default) {
            return Err(conflict);
        }
        let removed = self.overrides.remove(&action).is_some();
        if removed {
            self.update_cached_label(action);
        }
        Ok(removed)
    }

    pub fn reset_all(&mut self) {
        self.overrides.clear();
        for (idx, action) in ShortcutAction::ALL.into_iter().enumerate() {
            self.formatted_cache[idx] = action.default_chord().format_label();
        }
    }

    pub fn is_customized(&self, action: ShortcutAction) -> bool {
        self.overrides.contains_key(&action)
    }
}

fn is_bare_modifier_key(key: egui::Key) -> bool {
    matches!(
        key,
        egui::Key::ShiftLeft
            | egui::Key::ShiftRight
            | egui::Key::ControlLeft
            | egui::Key::ControlRight
            | egui::Key::AltLeft
            | egui::Key::AltRight
            | egui::Key::SuperLeft
            | egui::Key::SuperRight
    )
}

fn key_to_name(key: egui::Key) -> &'static str {
    match key {
        egui::Key::A => "A",
        egui::Key::B => "B",
        egui::Key::C => "C",
        egui::Key::D => "D",
        egui::Key::E => "E",
        egui::Key::F => "F",
        egui::Key::G => "G",
        egui::Key::H => "H",
        egui::Key::I => "I",
        egui::Key::J => "J",
        egui::Key::K => "K",
        egui::Key::L => "L",
        egui::Key::M => "M",
        egui::Key::N => "N",
        egui::Key::O => "O",
        egui::Key::P => "P",
        egui::Key::Q => "Q",
        egui::Key::R => "R",
        egui::Key::S => "S",
        egui::Key::T => "T",
        egui::Key::U => "U",
        egui::Key::V => "V",
        egui::Key::W => "W",
        egui::Key::X => "X",
        egui::Key::Y => "Y",
        egui::Key::Z => "Z",
        egui::Key::Num0 => "0",
        egui::Key::Num1 => "1",
        egui::Key::Num2 => "2",
        egui::Key::Num3 => "3",
        egui::Key::Num4 => "4",
        egui::Key::Num5 => "5",
        egui::Key::Num6 => "6",
        egui::Key::Num7 => "7",
        egui::Key::Num8 => "8",
        egui::Key::Num9 => "9",
        egui::Key::F1 => "F1",
        egui::Key::F2 => "F2",
        egui::Key::F3 => "F3",
        egui::Key::F4 => "F4",
        egui::Key::F5 => "F5",
        egui::Key::F6 => "F6",
        egui::Key::F7 => "F7",
        egui::Key::F8 => "F8",
        egui::Key::F9 => "F9",
        egui::Key::F10 => "F10",
        egui::Key::F11 => "F11",
        egui::Key::F12 => "F12",
        egui::Key::Space => "Space",
        egui::Key::Enter => "Enter",
        egui::Key::Tab => "Tab",
        egui::Key::Backspace => "Backspace",
        egui::Key::Delete => "Delete",
        egui::Key::Insert => "Insert",
        egui::Key::Home => "Home",
        egui::Key::End => "End",
        egui::Key::PageUp => "PageUp",
        egui::Key::PageDown => "PageDown",
        egui::Key::ArrowUp => "Up",
        egui::Key::ArrowDown => "Down",
        egui::Key::ArrowLeft => "Left",
        egui::Key::ArrowRight => "Right",
        egui::Key::Escape => "Escape",
        egui::Key::Comma => "Comma",
        egui::Key::Period => "Period",
        egui::Key::Slash => "Slash",
        egui::Key::Backslash => "Backslash",
        egui::Key::Backtick => "Backtick",
        egui::Key::Minus => "Minus",
        egui::Key::Plus => "Plus",
        egui::Key::Equals => "Equals",
        egui::Key::Semicolon => "Semicolon",
        egui::Key::Quote => "Quote",
        egui::Key::OpenBracket => "OpenBracket",
        egui::Key::CloseBracket => "CloseBracket",
        // Every remaining egui::Key variant serializes using its canonical egui::Key::name()
        // so bindings never serialize as "Unknown" or vanish across restarts.
        other => other.name(),
    }
}

fn parse_key_name(name: &str) -> Option<egui::Key> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "a" => Some(egui::Key::A),
        "b" => Some(egui::Key::B),
        "c" => Some(egui::Key::C),
        "d" => Some(egui::Key::D),
        "e" => Some(egui::Key::E),
        "f" => Some(egui::Key::F),
        "g" => Some(egui::Key::G),
        "h" => Some(egui::Key::H),
        "i" => Some(egui::Key::I),
        "j" => Some(egui::Key::J),
        "k" => Some(egui::Key::K),
        "l" => Some(egui::Key::L),
        "m" => Some(egui::Key::M),
        "n" => Some(egui::Key::N),
        "o" => Some(egui::Key::O),
        "p" => Some(egui::Key::P),
        "q" => Some(egui::Key::Q),
        "r" => Some(egui::Key::R),
        "s" => Some(egui::Key::S),
        "t" => Some(egui::Key::T),
        "u" => Some(egui::Key::U),
        "v" => Some(egui::Key::V),
        "w" => Some(egui::Key::W),
        "x" => Some(egui::Key::X),
        "y" => Some(egui::Key::Y),
        "z" => Some(egui::Key::Z),
        "0" | "num0" => Some(egui::Key::Num0),
        "1" | "num1" => Some(egui::Key::Num1),
        "2" | "num2" => Some(egui::Key::Num2),
        "3" | "num3" => Some(egui::Key::Num3),
        "4" | "num4" => Some(egui::Key::Num4),
        "5" | "num5" => Some(egui::Key::Num5),
        "6" | "num6" => Some(egui::Key::Num6),
        "7" | "num7" => Some(egui::Key::Num7),
        "8" | "num8" => Some(egui::Key::Num8),
        "9" | "num9" => Some(egui::Key::Num9),
        "f1" => Some(egui::Key::F1),
        "f2" => Some(egui::Key::F2),
        "f3" => Some(egui::Key::F3),
        "f4" => Some(egui::Key::F4),
        "f5" => Some(egui::Key::F5),
        "f6" => Some(egui::Key::F6),
        "f7" => Some(egui::Key::F7),
        "f8" => Some(egui::Key::F8),
        "f9" => Some(egui::Key::F9),
        "f10" => Some(egui::Key::F10),
        "f11" => Some(egui::Key::F11),
        "f12" => Some(egui::Key::F12),
        "space" => Some(egui::Key::Space),
        "enter" | "return" => Some(egui::Key::Enter),
        "tab" => Some(egui::Key::Tab),
        "backspace" => Some(egui::Key::Backspace),
        "delete" | "del" => Some(egui::Key::Delete),
        "insert" | "ins" => Some(egui::Key::Insert),
        "home" => Some(egui::Key::Home),
        "end" => Some(egui::Key::End),
        "pageup" | "pgup" => Some(egui::Key::PageUp),
        "pagedown" | "pgdn" => Some(egui::Key::PageDown),
        "up" | "arrowup" => Some(egui::Key::ArrowUp),
        "down" | "arrowdown" => Some(egui::Key::ArrowDown),
        "left" | "arrowleft" => Some(egui::Key::ArrowLeft),
        "right" | "arrowright" => Some(egui::Key::ArrowRight),
        "escape" | "esc" => Some(egui::Key::Escape),
        "comma" | "," => Some(egui::Key::Comma),
        "period" | "." => Some(egui::Key::Period),
        "slash" | "/" => Some(egui::Key::Slash),
        "backslash" | "\\" => Some(egui::Key::Backslash),
        "backtick" | "`" | "~" => Some(egui::Key::Backtick),
        "minus" | "-" => Some(egui::Key::Minus),
        "plus" => Some(egui::Key::Plus),
        "equals" | "=" => Some(egui::Key::Equals),
        "semicolon" | ";" => Some(egui::Key::Semicolon),
        "quote" | "'" => Some(egui::Key::Quote),
        "openbracket" | "[" => Some(egui::Key::OpenBracket),
        "closebracket" | "]" => Some(egui::Key::CloseBracket),
        _ => egui::Key::from_name(trimmed).or_else(|| {
            egui::Key::ALL
                .iter()
                .copied()
                .find(|k| k.name().eq_ignore_ascii_case(trimmed))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(filename: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("nautix_shortcuts_test_{nanos}"))
            .join(filename)
    }

    #[test]
    fn all_actions_roundtrip_keys_and_default_chords() {
        assert_eq!(ShortcutAction::ALL.len(), 37);
        let store = ShortcutStore::default();
        assert_eq!(
            store.chord(ShortcutAction::ToggleTerminalPanel),
            KeyChord::new(false, false, false, egui::Key::F4)
        );
        assert_eq!(
            store.chord(ShortcutAction::OpenTerminal),
            KeyChord::new(false, true, false, egui::Key::F4)
        );
        assert_eq!(
            store.chord(ShortcutAction::ToggleFoldersPanel),
            KeyChord::new(false, false, false, egui::Key::F7)
        );
        assert_eq!(
            store.chord(ShortcutAction::ToggleSelectionMode),
            KeyChord::new(false, false, false, egui::Key::Space)
        );
        assert_eq!(store.label(ShortcutAction::ToggleSelectionMode), "Space");
        assert_eq!(
            store.chord(ShortcutAction::QuickLook),
            KeyChord::new(false, true, false, egui::Key::Space)
        );
        assert_eq!(store.label(ShortcutAction::QuickLook), "Shift+Space");
        for action in ShortcutAction::ALL {
            assert_eq!(ShortcutAction::from_key(action.key()), Some(action));
            assert!(!action.label().is_empty());
            assert!(!action.category().is_empty());
            let chord = action.default_chord();
            let formatted = chord.format_label();
            assert_eq!(store.label(action), formatted);
            assert_eq!(
                KeyChord::parse_chord(&formatted),
                Some(chord),
                "roundtrip failed for {action:?} ({formatted})"
            );
        }
    }

    #[test]
    fn shortcuts_ini_save_load_rebind_and_reset() {
        let path = unique_temp_path("shortcuts.ini");
        let mut store = ShortcutStore::default();
        assert!(!store.is_customized(ShortcutAction::QuickLook));

        let custom = KeyChord::new(true, false, true, egui::Key::Q);
        store.set(ShortcutAction::QuickLook, custom);
        assert!(store.is_customized(ShortcutAction::QuickLook));
        assert_eq!(store.chord(ShortcutAction::QuickLook), custom);

        store.save_to(&path).expect("save shortcuts.ini");
        let loaded = ShortcutStore::load_from(&path);
        assert_eq!(loaded.chord(ShortcutAction::QuickLook), custom);
        assert!(loaded.is_customized(ShortcutAction::QuickLook));
        assert!(!loaded.is_customized(ShortcutAction::NewTab));

        assert_eq!(store.try_reset(ShortcutAction::QuickLook), Ok(true));
        assert!(!store.is_customized(ShortcutAction::QuickLook));
        assert_eq!(
            store.chord(ShortcutAction::QuickLook),
            ShortcutAction::QuickLook.default_chord()
        );

        store.set(
            ShortcutAction::NewTab,
            KeyChord::new(true, true, false, egui::Key::N),
        );
        store.reset_all();
        assert!(!store.is_customized(ShortcutAction::NewTab));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn key_chord_matches_and_capture_pressed() {
        let chord = KeyChord::new(true, true, false, egui::Key::P);
        let mut input = egui::InputState::default();
        input.modifiers = egui::Modifiers {
            ctrl: true,
            shift: true,
            alt: false,
            ..Default::default()
        };
        input.events.push(egui::Event::Key {
            key: egui::Key::P,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: input.modifiers,
        });

        assert!(chord.matches(&input));
        assert_eq!(KeyChord::capture_pressed(&input), Some(chord));

        let other = KeyChord::new(true, false, false, egui::Key::P);
        assert!(!other.matches(&input));
    }

    #[test]
    fn default_shortcuts_have_zero_internal_or_fixed_conflicts() {
        let store = ShortcutStore::default();
        assert!(
            store.all_conflicts().is_empty(),
            "default shortcuts must not collide: {:?}",
            store.all_conflicts()
        );
    }

    #[test]
    fn conflict_detection_catches_configurable_and_fixed_app_chords() {
        let mut store = ShortcutStore::default();

        // Colliding with another configurable action (ToggleHidden = Ctrl+H)
        let ctrl_h = ShortcutAction::ToggleHidden.default_chord();
        assert_eq!(
            store.find_conflict(ShortcutAction::NewTab, ctrl_h),
            Some(ShortcutConflict::Action(ShortcutAction::ToggleHidden))
        );
        assert_eq!(
            store.try_set(ShortcutAction::NewTab, ctrl_h),
            Err(ShortcutConflict::Action(ShortcutAction::ToggleHidden))
        );
        // Unchanged after failed try_set
        assert_eq!(
            store.chord(ShortcutAction::NewTab),
            ShortcutAction::NewTab.default_chord()
        );

        // Colliding with fixed app chords (KEY-04 & core clipboard/undo/redo/select)
        for (chord, expected_substr) in [
            (KeyChord::new(true, false, false, egui::Key::C), "Copy"),
            (KeyChord::new(true, false, false, egui::Key::X), "Cut"),
            (KeyChord::new(true, false, false, egui::Key::V), "Paste"),
            (KeyChord::new(true, false, false, egui::Key::Z), "Undo"),
            (KeyChord::new(true, false, false, egui::Key::Y), "Redo"),
            (KeyChord::new(true, true, false, egui::Key::Z), "Redo"),
            (KeyChord::new(true, false, false, egui::Key::A), "Select All"),
            (
                KeyChord::new(true, true, false, egui::Key::H),
                "Properties + Checksums",
            ),
        ] {
            let err = store
                .try_set(ShortcutAction::ToggleHidden, chord)
                .expect_err("fixed chord must be rejected");
            match err {
                ShortcutConflict::Fixed { label, .. } => {
                    assert!(
                        label.contains(expected_substr),
                        "expected {expected_substr} in {label}"
                    );
                    assert!(err.description().contains("fixed shortcut"));
                }
                other => panic!("expected Fixed conflict for {chord:?}, got {other:?}"),
            }
        }

        // Non-conflicting chords succeed (including Shift+H, which is not a fixed chord)
        assert_eq!(
            store.find_conflict(
                ShortcutAction::ToggleHidden,
                KeyChord::new(false, true, false, egui::Key::H)
            ),
            None
        );
        let free_chord = KeyChord::new(true, false, true, egui::Key::H);
        assert!(store.try_set(ShortcutAction::ToggleHidden, free_chord).is_ok());
        assert_eq!(store.chord(ShortcutAction::ToggleHidden), free_chord);
        assert!(store.is_customized(ShortcutAction::ToggleHidden));

        // set_or_swap swaps with another configurable action cleanly
        let new_tab_default = ShortcutAction::NewTab.default_chord();
        let swapped = store
            .set_or_swap(ShortcutAction::ToggleHidden, new_tab_default)
            .expect("swap between configurable actions should succeed");
        assert_eq!(swapped, Some(ShortcutAction::NewTab));
        assert_eq!(store.chord(ShortcutAction::ToggleHidden), new_tab_default);
        assert_eq!(store.chord(ShortcutAction::NewTab), free_chord);

        // set_or_swap rejects fixed chords without mutating
        assert!(
            store
                .set_or_swap(
                    ShortcutAction::NewTab,
                    KeyChord::new(true, false, false, egui::Key::C)
                )
                .is_err()
        );
        assert_eq!(store.chord(ShortcutAction::NewTab), free_chord);
    }

    #[test]
    fn single_action_reset_respects_other_overrides_and_try_reset_detects_stolen_default() {
        let mut store = ShortcutStore::default();
        let free_a = KeyChord::new(true, false, true, egui::Key::Q);
        let free_b = KeyChord::new(true, false, true, egui::Key::W);

        store.try_set(ShortcutAction::QuickLook, free_a).unwrap();
        store.try_set(ShortcutAction::Refresh, free_b).unwrap();

        // Resetting QuickLook leaves Refresh untouched
        assert_eq!(store.try_reset(ShortcutAction::QuickLook), Ok(true));
        assert!(!store.is_customized(ShortcutAction::QuickLook));
        assert!(store.is_customized(ShortcutAction::Refresh));
        assert_eq!(store.try_reset(ShortcutAction::QuickLook), Ok(false));

        // If another action stole Refresh's default (F5), try_reset surfaces the conflict
        let f5 = ShortcutAction::Refresh.default_chord();
        store.try_set(ShortcutAction::QuickLook, f5).unwrap();
        assert_eq!(
            store.try_reset(ShortcutAction::Refresh),
            Err(ShortcutConflict::Action(ShortcutAction::QuickLook))
        );
        assert!(store.is_customized(ShortcutAction::Refresh));

        // Once QuickLook is reset, try_reset(Refresh) succeeds
        assert_eq!(store.try_reset(ShortcutAction::QuickLook), Ok(true));
        assert_eq!(store.try_reset(ShortcutAction::Refresh), Ok(true));
        assert!(!store.is_customized(ShortcutAction::Refresh));
    }

    #[test]
    fn shortcuts_save_reports_error_when_target_is_directory() {
        let dir = unique_temp_path("shortcuts_as_dir");
        fs::create_dir_all(&dir).unwrap();
        let store = ShortcutStore::default();
        assert!(store.save_to(&dir).is_err());
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn load_from_rejects_conflicts_and_preserves_valid_swaps() {
        let path = unique_temp_path("conflicts.ini");
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        // 1. Fixed conflict (Ctrl+C) and colliding default (Ctrl+H owned by toggle_hidden) must be rejected.
        fs::write(
            &path,
            "[shortcuts]\nnew_tab=Ctrl+C\nclose_tab=Ctrl+H\nquick_look=Ctrl+Alt+Q\nrefresh=Ctrl+Alt+Q\n",
        )
        .unwrap();
        let loaded = ShortcutStore::load_from(&path);
        assert!(loaded.all_conflicts().is_empty());
        assert_eq!(loaded.chord(ShortcutAction::NewTab), ShortcutAction::NewTab.default_chord());
        assert_eq!(loaded.chord(ShortcutAction::CloseTab), ShortcutAction::CloseTab.default_chord());
        assert_eq!(
            loaded.chord(ShortcutAction::QuickLook),
            KeyChord::new(true, false, true, egui::Key::Q)
        );
        assert_eq!(loaded.chord(ShortcutAction::Refresh), ShortcutAction::Refresh.default_chord());

        // 2. Valid mutual swap saved by `set_or_swap` round-trips cleanly with zero conflicts.
        let mut swapped = ShortcutStore::default();
        swapped
            .set_or_swap(ShortcutAction::NewTab, ShortcutAction::ToggleHidden.default_chord())
            .unwrap();
        swapped.save_to(&path).unwrap();
        let reloaded = ShortcutStore::load_from(&path);
        assert!(reloaded.all_conflicts().is_empty());
        assert_eq!(reloaded, swapped);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn all_egui_keys_roundtrip_without_unknown_and_fixed_nav_chords_blocked() {
        for &key in egui::Key::ALL {
            let chord = KeyChord::new(true, false, true, key);
            let label = chord.format_label();
            assert!(
                !label.contains("Unknown"),
                "key {key:?} formatted as Unknown: {label}"
            );
            assert_eq!(
                KeyChord::parse_chord(&label),
                Some(chord),
                "roundtrip failed for {key:?} ({label})"
            );
        }

        // Bare modifier press must be ignored by capture_pressed
        let mut mod_input = egui::InputState::default();
        mod_input.events.push(egui::Event::Key {
            key: egui::Key::ControlLeft,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        });
        assert_eq!(KeyChord::capture_pressed(&mod_input), None);

        // Newly synced fixed chords reject conflicting rebinds
        let mut store = ShortcutStore::default();
        for chord in [
            KeyChord::new(false, false, false, egui::Key::Enter),
            KeyChord::new(false, true, false, egui::Key::Enter),
            KeyChord::new(false, false, false, egui::Key::Backspace),
            KeyChord::new(false, false, true, egui::Key::Home),
            KeyChord::new(false, false, true, egui::Key::ArrowDown),
            KeyChord::new(false, false, false, egui::Key::ArrowUp),
            KeyChord::new(false, true, false, egui::Key::ArrowDown),
            KeyChord::new(true, true, false, egui::Key::Plus),
            KeyChord::new(true, true, false, egui::Key::Equals),
            KeyChord::new(true, true, false, egui::Key::Minus),
        ] {
            assert!(
                store.try_set(ShortcutAction::ToggleHidden, chord).is_err(),
                "expected fixed chord {chord:?} to be blocked"
            );
        }
    }

    #[test]
    fn load_error_blocks_overwriting_corrupt_or_unreadable_shortcuts() {
        let path = unique_temp_path("corrupt_shortcuts.ini");
        let base = path.parent().unwrap();
        fs::create_dir_all(base).unwrap();
        let invalid = b"[shortcuts]\nquick_look=Ctrl+\xff\n";
        fs::write(&path, invalid).unwrap();

        let mut loaded = ShortcutStore::load_from(&path);
        assert!(loaded.load_error().is_some());
        loaded.set(
            ShortcutAction::QuickLook,
            KeyChord::new(true, false, true, egui::Key::Q),
        );
        assert!(loaded.save_to(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), invalid);

        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let perm_path = base.join("unreadable_shortcuts.ini");
            let orig = b"[shortcuts]\nnew_tab=Ctrl+Alt+N\n";
            fs::write(&perm_path, orig).unwrap();
            fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o000)).unwrap();

            let loaded_ro = ShortcutStore::load_from(&perm_path);
            assert!(loaded_ro.load_error().is_some());
            assert!(loaded_ro.save_to(&perm_path).is_err());

            fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(fs::read(&perm_path).unwrap(), orig);
        }

        let _ = fs::remove_dir_all(base);
    }
}
