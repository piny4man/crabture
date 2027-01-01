#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AreaSelection {
    pub rect: (u32, u32, u32, u32),
    pub surface_size: (u32, u32),
    pub output_name: Option<String>,
    /// Shapes drawn on the area in the editor, in `rect`'s pixels relative
    /// to its top-left corner.  Drawn onto the capture before it is used.
    pub annotations: Vec<crate::editor::Shape>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FullScreenSelection {
    pub output_name: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowSelection {
    pub point: (u32, u32),
    pub surface_size: (u32, u32),
    pub output_name: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OutputDestination {
    #[default]
    Clipboard,
    Save,
    CopyAndSave,
    /// Keep the capture on top of the screen in a pin (`F3`).  One capture
    /// at a time: the output chip never cycles here and it is never stored.
    Pin,
}

impl OutputDestination {
    pub fn next(self) -> Self {
        match self {
            Self::Clipboard => Self::Save,
            Self::Save => Self::CopyAndSave,
            Self::CopyAndSave | Self::Pin => Self::Clipboard,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clipboard => "clipboard",
            Self::Save => "save",
            Self::CopyAndSave => "copy_and_save",
            Self::Pin => "pin",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value {
            "clipboard" => Some(Self::Clipboard),
            "save" => Some(Self::Save),
            "copy_and_save" => Some(Self::CopyAndSave),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GraphicalFormat {
    Png,
    Jpg,
}

impl GraphicalFormat {
    pub fn next(self) -> Self {
        match self {
            Self::Png => Self::Jpg,
            Self::Jpg => Self::Png,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpg => "jpg",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value {
            "png" => Some(Self::Png),
            "jpg" | "jpeg" => Some(Self::Jpg),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SaveLocationChoice {
    Screenshots,
    CurrentDirectory,
}

impl SaveLocationChoice {
    pub fn next(self) -> Self {
        match self {
            Self::Screenshots => Self::CurrentDirectory,
            Self::CurrentDirectory => Self::Screenshots,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Screenshots => "screenshots",
            Self::CurrentDirectory => "current_directory",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value {
            "screenshots" => Some(Self::Screenshots),
            "current_directory" => Some(Self::CurrentDirectory),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GraphicalPreferences {
    pub output: OutputDestination,
    pub format: GraphicalFormat,
    pub location: SaveLocationChoice,
    pub mode: CaptureMode,
    /// Whether the compositor draws the pointer into the capture.  The screen
    /// is frozen before the toolbar shows, so a change applies to the next one.
    pub cursor: bool,
    /// Whether crosshair guides cross every output through the pointer
    /// while selecting an area (`g`).
    pub guides: bool,
    /// Whether releasing the mouse finishes the capture at once.
    pub quick: QuickMode,
}

/// Quick mode: what a mouse release does when it ends the capture by itself,
/// with no toolbar step.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum QuickMode {
    #[default]
    Off,
    Copy,
    Save,
}

impl QuickMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Copy => "copy",
            Self::Save => "save",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "copy" => Some(Self::Copy),
            "save" => Some(Self::Save),
            _ => None,
        }
    }
}

impl GraphicalPreferences {
    /// The preferences a mouse release finishes the capture with, or `None`
    /// for the normal flow: quick mode is off, or `keep_flow` (the modifier
    /// held on release) asks to adjust first.
    pub fn quick_release(self, keep_flow: bool) -> Option<Self> {
        let output = match self.quick {
            _ if keep_flow => return None,
            QuickMode::Off => return None,
            QuickMode::Copy => OutputDestination::Clipboard,
            QuickMode::Save => OutputDestination::Save,
        };
        Some(Self { output, ..self })
    }
}

impl Default for GraphicalPreferences {
    fn default() -> Self {
        Self {
            output: OutputDestination::Clipboard,
            format: GraphicalFormat::Png,
            location: SaveLocationChoice::Screenshots,
            mode: CaptureMode::Area,
            cursor: false,
            guides: false,
            quick: QuickMode::Off,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureMode {
    Area,
    Window,
    FullScreen,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionCommand {
    SetMode(CaptureMode),
    SetOutput(OutputDestination),
    SetFormat(GraphicalFormat),
    SetLocation(SaveLocationChoice),
    SetCursor(bool),
    SetGuides(bool),
    CaptureArea(AreaSelection, GraphicalPreferences),
    CaptureWindow(WindowSelection, GraphicalPreferences),
    CaptureFullScreen(FullScreenSelection, GraphicalPreferences),
    /// Copy a color picked with the loupe, as `#rrggbb`, and end the session.
    CopyColor(String),
    Capture,
    /// Capture as `Capture` does, into a pin on top of the screen.
    Pin,
    /// Open the annotation editor on the confirmed area.
    Annotate,
    /// A command for the annotation editor.
    Edit(crate::editor::EditCommand),
    Cancel,
}

impl SessionCommand {
    /// This capture, sent to a pin instead of its output.  Anything else is
    /// left as it is.
    pub fn pinned(mut self) -> Self {
        if let Self::CaptureArea(_, preferences)
        | Self::CaptureWindow(_, preferences)
        | Self::CaptureFullScreen(_, preferences) = &mut self
        {
            preferences.output = OutputDestination::Pin;
        }
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionOutcome {
    Continue,
    Cancelled,
    CaptureArea(AreaSelection, GraphicalPreferences),
    CaptureWindow(WindowSelection, GraphicalPreferences),
    CaptureFullScreen(FullScreenSelection, GraphicalPreferences),
    CopyColor(String),
    Unsupported(String),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CaptureSession {
    preferences: GraphicalPreferences,
}

impl CaptureSession {
    pub fn with_preferences(preferences: GraphicalPreferences) -> Self {
        Self { preferences }
    }

    pub fn preferences(&self) -> GraphicalPreferences {
        self.preferences
    }

    #[cfg(test)]
    pub fn controls() -> [&'static str; 8] {
        [
            "Area",
            "Window",
            "Full Screen",
            "Output",
            "Location",
            "Format",
            "Capture",
            "Cancel",
        ]
    }

    pub fn handle(&mut self, command: SessionCommand) -> SessionOutcome {
        match command {
            SessionCommand::SetMode(mode) => {
                self.preferences.mode = mode;
                SessionOutcome::Continue
            }
            SessionCommand::SetOutput(output) => {
                self.preferences.output = output;
                SessionOutcome::Continue
            }
            SessionCommand::SetFormat(format) => {
                self.preferences.format = format;
                SessionOutcome::Continue
            }
            SessionCommand::SetLocation(location) => {
                self.preferences.location = location;
                SessionOutcome::Continue
            }
            SessionCommand::SetCursor(cursor) => {
                self.preferences.cursor = cursor;
                SessionOutcome::Continue
            }
            SessionCommand::SetGuides(guides) => {
                self.preferences.guides = guides;
                SessionOutcome::Continue
            }
            SessionCommand::CaptureArea(selection, preferences)
                if preferences.mode == CaptureMode::Area =>
            {
                self.preferences = preferences;
                SessionOutcome::CaptureArea(selection, preferences)
            }
            SessionCommand::CaptureArea(_, _) => {
                SessionOutcome::Unsupported(self.unsupported_message())
            }
            SessionCommand::CaptureWindow(selection, preferences)
                if preferences.mode == CaptureMode::Window =>
            {
                self.preferences = preferences;
                SessionOutcome::CaptureWindow(selection, preferences)
            }
            SessionCommand::CaptureWindow(_, _) => {
                SessionOutcome::Unsupported(self.unsupported_message())
            }
            SessionCommand::CaptureFullScreen(selection, preferences)
                if preferences.mode == CaptureMode::FullScreen =>
            {
                self.preferences = preferences;
                SessionOutcome::CaptureFullScreen(selection, preferences)
            }
            SessionCommand::CaptureFullScreen(_, _) => {
                SessionOutcome::Unsupported(self.unsupported_message())
            }
            SessionCommand::CopyColor(color) => SessionOutcome::CopyColor(color),
            SessionCommand::Cancel => SessionOutcome::Cancelled,
            // The overlay owns the editor: these never end the session.
            SessionCommand::Annotate | SessionCommand::Edit(_) => SessionOutcome::Continue,
            SessionCommand::Capture | SessionCommand::Pin => {
                SessionOutcome::Unsupported(self.unsupported_message())
            }
        }
    }

    fn unsupported_message(&self) -> String {
        match self.preferences.mode {
            CaptureMode::Area => {
                "Draw an area before capturing, or use --select for direct area capture."
            }
            CaptureMode::Window => "Click a window before capturing, or switch to Area/Full Screen if window capture is unavailable.",
            CaptureMode::FullScreen => "Full screen capture could not determine a target display; try --list-monitors or --monitor <N>.",
        }
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinning_sends_a_capture_to_a_pin_instead_of_its_output() {
        let preferences = GraphicalPreferences {
            output: OutputDestination::Save,
            ..GraphicalPreferences::default()
        };
        let pinned = GraphicalPreferences {
            output: OutputDestination::Pin,
            ..preferences
        };
        let area = AreaSelection {
            rect: (1, 2, 30, 40),
            surface_size: (100, 100),
            output_name: Some("DP-1".into()),
            annotations: Vec::new(),
        };
        assert_eq!(
            SessionCommand::CaptureArea(area.clone(), preferences).pinned(),
            SessionCommand::CaptureArea(area, pinned)
        );
        let screen = FullScreenSelection { output_name: None };
        assert_eq!(
            SessionCommand::CaptureFullScreen(screen.clone(), preferences).pinned(),
            SessionCommand::CaptureFullScreen(screen, pinned)
        );
        let window = WindowSelection {
            point: (5, 5),
            surface_size: (100, 100),
            output_name: None,
        };
        assert_eq!(
            SessionCommand::CaptureWindow(window.clone(), preferences).pinned(),
            SessionCommand::CaptureWindow(window, pinned)
        );
        // With nothing to capture yet, there is nothing to pin.
        assert_eq!(SessionCommand::Capture.pinned(), SessionCommand::Capture);
    }

    #[test]
    fn the_output_chip_never_cycles_to_pin() {
        let mut output = OutputDestination::Clipboard;
        for _ in 0..6 {
            output = output.next();
            assert_ne!(output, OutputDestination::Pin);
        }
        assert_eq!(OutputDestination::Pin.next(), OutputDestination::Clipboard);
        assert_eq!(OutputDestination::from_str("pin"), None);
    }

    #[test]
    fn exposes_phase_one_toolbar_controls() {
        assert_eq!(
            CaptureSession::controls(),
            [
                "Area",
                "Window",
                "Full Screen",
                "Output",
                "Location",
                "Format",
                "Capture",
                "Cancel",
            ]
        );
    }

    #[test]
    fn quick_mode_finishes_a_release_with_its_own_output() {
        let preferences = GraphicalPreferences {
            output: OutputDestination::CopyAndSave,
            ..GraphicalPreferences::default()
        };
        assert_eq!(preferences.quick_release(false), None);

        let copy = GraphicalPreferences {
            quick: QuickMode::Copy,
            ..preferences
        };
        assert_eq!(
            copy.quick_release(false),
            Some(GraphicalPreferences {
                output: OutputDestination::Clipboard,
                ..copy
            })
        );
        let save = GraphicalPreferences {
            quick: QuickMode::Save,
            ..preferences
        };
        assert_eq!(
            save.quick_release(false),
            Some(GraphicalPreferences {
                output: OutputDestination::Save,
                ..save
            })
        );
    }

    #[test]
    fn the_modifier_on_release_keeps_the_normal_flow() {
        let quick = GraphicalPreferences {
            quick: QuickMode::Copy,
            ..GraphicalPreferences::default()
        };
        assert_eq!(quick.quick_release(true), None);
    }

    #[test]
    fn quick_mode_names_round_trip() {
        for mode in [QuickMode::Off, QuickMode::Copy, QuickMode::Save] {
            assert_eq!(QuickMode::from_str(mode.as_str()), Some(mode));
        }
        assert_eq!(QuickMode::from_str("fast"), None);
    }

    #[test]
    fn a_picked_color_ends_the_session_to_be_copied() {
        let mut session = CaptureSession::default();

        assert_eq!(
            session.handle(SessionCommand::CopyColor("#ab12cd".into())),
            SessionOutcome::CopyColor("#ab12cd".into())
        );
    }

    #[test]
    fn mode_changes_continue_session() {
        let mut session = CaptureSession::default();

        assert_eq!(
            session.handle(SessionCommand::SetMode(CaptureMode::Window)),
            SessionOutcome::Continue
        );
        assert_eq!(session.preferences().mode, CaptureMode::Window);
    }

    #[test]
    fn area_capture_requests_clipboard_output() {
        let mut session = CaptureSession::default();
        let selection = AreaSelection {
            rect: (10, 20, 30, 40),
            surface_size: (800, 600),
            output_name: Some("eDP-1".to_string()),
            annotations: Vec::new(),
        };
        let preferences = session.preferences();

        assert_eq!(
            session.handle(SessionCommand::CaptureArea(selection.clone(), preferences)),
            SessionOutcome::CaptureArea(selection, preferences)
        );
    }

    #[test]
    fn full_screen_capture_requests_current_output() {
        let mut session = CaptureSession::with_preferences(GraphicalPreferences {
            mode: CaptureMode::FullScreen,
            ..GraphicalPreferences::default()
        });
        let selection = FullScreenSelection {
            output_name: Some("eDP-1".to_string()),
        };
        let preferences = session.preferences();

        assert_eq!(
            session.handle(SessionCommand::CaptureFullScreen(
                selection.clone(),
                preferences
            )),
            SessionOutcome::CaptureFullScreen(selection, preferences)
        );
    }

    #[test]
    fn window_capture_requests_target_point() {
        let mut session = CaptureSession::with_preferences(GraphicalPreferences {
            mode: CaptureMode::Window,
            ..GraphicalPreferences::default()
        });
        let selection = WindowSelection {
            point: (120, 80),
            surface_size: (800, 600),
            output_name: Some("eDP-1".to_string()),
        };
        let preferences = session.preferences();

        assert_eq!(
            session.handle(SessionCommand::CaptureWindow(
                selection.clone(),
                preferences
            )),
            SessionOutcome::CaptureWindow(selection, preferences)
        );
    }

    #[test]
    fn window_capture_uses_overlay_preferences_after_toolbar_mode_change() {
        let mut session = CaptureSession::default();
        let preferences = GraphicalPreferences {
            mode: CaptureMode::Window,
            ..session.preferences()
        };
        let selection = WindowSelection {
            point: (120, 80),
            surface_size: (800, 600),
            output_name: Some("eDP-1".to_string()),
        };

        assert_eq!(
            session.handle(SessionCommand::CaptureWindow(
                selection.clone(),
                preferences
            )),
            SessionOutcome::CaptureWindow(selection, preferences)
        );
    }

    #[test]
    fn full_screen_capture_uses_overlay_preferences_after_toolbar_mode_change() {
        let mut session = CaptureSession::default();
        let preferences = GraphicalPreferences {
            mode: CaptureMode::FullScreen,
            ..session.preferences()
        };
        let selection = FullScreenSelection {
            output_name: Some("eDP-1".to_string()),
        };

        assert_eq!(
            session.handle(SessionCommand::CaptureFullScreen(
                selection.clone(),
                preferences
            )),
            SessionOutcome::CaptureFullScreen(selection, preferences)
        );
    }

    #[test]
    fn output_format_and_location_changes_continue_session() {
        let mut session = CaptureSession::default();

        assert_eq!(
            session.handle(SessionCommand::SetOutput(OutputDestination::Save)),
            SessionOutcome::Continue
        );
        assert_eq!(
            session.handle(SessionCommand::SetFormat(GraphicalFormat::Jpg)),
            SessionOutcome::Continue
        );
        assert_eq!(
            session.handle(SessionCommand::SetLocation(
                SaveLocationChoice::CurrentDirectory
            )),
            SessionOutcome::Continue
        );

        assert_eq!(session.preferences().output, OutputDestination::Save);
        assert_eq!(session.preferences().format, GraphicalFormat::Jpg);
        assert_eq!(
            session.preferences().location,
            SaveLocationChoice::CurrentDirectory
        );
    }

    #[test]
    fn the_cursor_is_hidden_until_it_is_turned_on() {
        let mut session = CaptureSession::default();
        assert!(!session.preferences().cursor);

        assert_eq!(
            session.handle(SessionCommand::SetCursor(true)),
            SessionOutcome::Continue
        );
        assert!(session.preferences().cursor);
    }

    #[test]
    fn the_guides_are_off_until_they_are_turned_on() {
        let mut session = CaptureSession::default();
        assert!(!session.preferences().guides);

        assert_eq!(
            session.handle(SessionCommand::SetGuides(true)),
            SessionOutcome::Continue
        );
        assert!(session.preferences().guides);
    }

    #[test]
    fn area_capture_requires_a_drawn_selection() {
        let mut session = CaptureSession::default();

        assert_eq!(
            session.handle(SessionCommand::Capture),
            SessionOutcome::Unsupported(
                "Draw an area before capturing, or use --select for direct area capture."
                    .to_string()
            )
        );
    }

    #[test]
    fn unsupported_modes_still_report_helpful_feedback() {
        let mut session = CaptureSession::default();

        session.handle(SessionCommand::SetMode(CaptureMode::Window));
        assert_eq!(
            session.handle(SessionCommand::Capture),
            SessionOutcome::Unsupported(
                "Click a window before capturing, or switch to Area/Full Screen if window capture is unavailable."
                    .to_string()
            )
        );
    }

    #[test]
    fn unsupported_feedback_is_actionable_for_every_mode() {
        let cases = [
            (
                CaptureMode::Area,
                "Draw an area before capturing, or use --select for direct area capture.",
            ),
            (
                CaptureMode::Window,
                "Click a window before capturing, or switch to Area/Full Screen if window capture is unavailable.",
            ),
            (
                CaptureMode::FullScreen,
                "Full screen capture could not determine a target display; try --list-monitors or --monitor <N>.",
            ),
        ];

        for (mode, message) in cases {
            let mut session = CaptureSession::with_preferences(GraphicalPreferences {
                mode,
                ..GraphicalPreferences::default()
            });

            assert_eq!(
                session.handle(SessionCommand::Capture),
                SessionOutcome::Unsupported(message.to_string())
            );
        }
    }

    #[test]
    fn cancel_is_consistent_from_every_mode() {
        for mode in [
            CaptureMode::Area,
            CaptureMode::Window,
            CaptureMode::FullScreen,
        ] {
            let mut session = CaptureSession::with_preferences(GraphicalPreferences {
                mode,
                ..GraphicalPreferences::default()
            });

            assert_eq!(
                session.handle(SessionCommand::Cancel),
                SessionOutcome::Cancelled
            );
        }
    }
}
