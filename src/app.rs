use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use fontdue::{Font, FontSettings, Metrics};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{
    BackendSelector, ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer,
    TimerMode,
};

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    System::Threading::{AttachThreadInput, GetCurrentThreadId},
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, SetActiveWindow, SetFocus},
        WindowsAndMessaging::{
            BringWindowToTop, GetClientRect, GetForegroundWindow, GetWindowThreadProcessId,
            SW_MAXIMIZE, SW_RESTORE, SetForegroundWindow, ShowWindow,
        },
    },
};

use crate::{
    document::{self, DocumentMetadata},
    editor::EditorSession,
    export::{self, ExportFormat, ExportScope},
    format,
    library::LibraryPaths,
    wbw_tools,
    world::{self, WorldSection},
};

const INITIAL_COLS: u16 = 112;
const INITIAL_ROWS: u16 = 34;
const PAD_X: f32 = 0.0;
const PAD_Y: f32 = 0.0;
const CELL_WIDTH: f32 = 8.0;
const CELL_HEIGHT: f32 = 18.0;
const FONT_SIZE: f32 = 14.0;
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const POMODORO_WRITE_SECS: u64 = 25 * 60;
const POMODORO_BREAK_SECS: u64 = 5 * 60;

// Retrofuturistic semigraphic icons for the TUI launcher.
// These private-use cells are intercepted by our terminal renderer and painted
// as 16×16 pixel panels spanning two character cells. They are not font icons.
const ICON_FOLDER: char = '\u{e100}';
const ICON_DOCUMENT: char = '\u{e101}';
const ICON_CODE: char = '\u{e102}';
const ICON_EXECUTABLE: char = '\u{e103}';
const ICON_COMPONENT: char = '\u{e104}';
const ICON_BUILD: char = '\u{e105}';
const ICON_IMAGE: char = '\u{e106}';
const ICON_AUDIO: char = '\u{e107}';
const ICON_VIDEO: char = '\u{e108}';
const ICON_ARCHIVE: char = '\u{e109}';
const ICON_PDF: char = '\u{e10a}';
const ICON_OFFICE: char = '\u{e10b}';
const ICON_LOCK: char = '\u{e10c}';
const ICON_RUST: char = '\u{e10d}';

const BG: Rgb = Rgb(0x28, 0x28, 0x28);
const FG: Rgb = Rgb(0xDF, 0xE8, 0xEF);
const CURSOR: Rgb = Rgb(0xE8, 0xCC, 0x83);
const PAGE_BG: Rgb = Rgb(0x1B, 0x1F, 0x21);
const PAGE_EDGE: Rgb = Rgb(0x3C, 0x43, 0x46);
const PAGE_MARGIN: Rgb = Rgb(0x30, 0x36, 0x39);

const FONT_BYTES: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/JetBrainsMonoNerdFontMono-Regular.ttf"
));

slint::slint! {
    export component ZenWindow inherits Window {
        title: "Zen Editor";
        preferred-width: 980px;
        preferred-height: 680px;
        min-width: 520px;
        min-height: 340px;
        no-frame: true;
        resize-border-width: 7px;
        background: #282828;

        in property <image> terminal-image;
        in property <string> version-text: "v0.0.0";
        in property <bool> zen-active: false;
        in property <bool> editor-active: false;
        in property <bool> pomodoro-prompt: false;
        in property <bool> pomodoro-break: false;
        in property <string> pomodoro-text: "";
        in property <string> word-count-text: "0 PAL";
        property <bool> symbols-open: false;
        callback key-input(string, bool, bool, bool);
        callback terminal-cell-has-text(float, float) -> bool;
        callback terminal-pointer(float, float, int);
        callback terminal-scroll(float, float, float);
        property <bool> terminal-selecting: false;
        property <bool> terminal-select-dragged: false;
        callback toggle-zen();
        callback close-window();
        callback start-pomodoro();
        callback insert-symbol(string);

        Image {
            x: 0;
            y: 0;
            width: 100%;
            height: 100%;
            source: root.terminal-image;
            image-fit: fill;
        }

        terminal-focus := FocusScope {
            x: 0;
            y: 0;
            width: 100%;
            height: 100%;
            focus-on-click: true;
            focus-on-tab-navigation: false;

            init => { self.focus(); }

            key-pressed(event) => {
                root.key-input(
                    event.text,
                    event.modifiers.control,
                    event.modifiers.alt,
                    event.modifiers.shift
                );
                accept
            }
        }

        // The complete surface remains draggable. A drag that starts on rendered
        // terminal text is reserved for Helix selection; blank surface keeps native window drag.
        window-drag-surface := WindowMoveArea {
            x: 0px;
            y: 0px;
            width: root.width;
            height: root.height;
            enabled: !root.zen-active && (!root.editor-active || !root.terminal-selecting);

            terminal-pointer-area := TouchArea {
                pointer-event(event) => {
                    if (event.button == PointerEventButton.left && event.kind == PointerEventKind.down) {
                        root.terminal-selecting = root.editor-active
                            && root.terminal-cell-has-text(self.mouse-x / 1px, self.mouse-y / 1px);
                        root.terminal-select-dragged = false;
                        if (root.terminal-selecting) {
                            root.terminal-pointer(self.mouse-x / 1px, self.mouse-y / 1px, 0);
                            EventResult.accept
                        } else {
                            // Do not consume blank client area: WindowMoveArea underneath
                            // remains the native drag target across the whole surface.
                            EventResult.reject
                        }
                    } else if (event.button == PointerEventButton.left && event.kind == PointerEventKind.up && root.terminal-selecting) {
                        root.terminal-pointer(self.mouse-x / 1px, self.mouse-y / 1px, 1);
                        if (!root.terminal-select-dragged) {
                            root.terminal-pointer(self.mouse-x / 1px, self.mouse-y / 1px, 3);
                        }
                        root.terminal-selecting = false;
                        root.terminal-select-dragged = false;
                        EventResult.accept
                    } else if (event.kind == PointerEventKind.cancel) {
                        root.terminal-selecting = false;
                        root.terminal-select-dragged = false;
                        EventResult.reject
                    } else if (root.terminal-selecting) {
                        EventResult.accept
                    } else {
                        EventResult.reject
                    }
                }
                moved => {
                    if (root.editor-active && root.terminal-selecting && self.pressed) {
                        root.terminal-select-dragged = true;
                        root.terminal-pointer(self.mouse-x / 1px, self.mouse-y / 1px, 2);
                    }
                }
                scroll-event(event) => {
                    if (root.editor-active) {
                        root.terminal-scroll(self.mouse-x / 1px, self.mouse-y / 1px, event.delta-y / 1px);
                        EventResult.accept
                    } else {
                        EventResult.reject
                    }
                }
            }
        }

        bottom-reveal := TouchArea {
            x: root.width - 260px;
            y: root.height - 10px;
            width: 260px;
            height: 10px;
            enabled: root.zen-active;
        }

        island := Rectangle {
            visible: root.editor-active;
            width: 266px;
            height: 22px;
            x: root.width - self.width - 4px;
            y: root.height - self.height - 2px;
            border-radius: 9px;
            background: rgba(10, 13, 20, 0.96);
            border-width: 1px;
            border-color: #2b3547;

            island-hover := TouchArea {
                x: 0; y: 0; width: parent.width; height: parent.height;
            }

            island-move := WindowMoveArea {
                x: 0; y: 0; width: parent.width; height: parent.height;
                enabled: !root.zen-active;
            }

            Text {
                x: 6px; y: 1px; width: 68px; height: 20px;
                text: root.word-count-text;
                color: #8db9bb;
                font-family: "Segoe UI Variable";
                font-size: 9px;
                horizontal-alignment: center;
                vertical-alignment: center;
            }

            Rectangle {
                x: 77px; y: 1px; width: 99px; height: 20px;
                border-radius: 7px;
                background: pomodoro-touch.pressed
                    ? #29384b
                    : pomodoro-touch.has-hover ? #172334 : transparent;
                Text {
                    width: 100%; height: 100%;
                    text: root.pomodoro-text != "" ? root.pomodoro-text : "POMODORO";
                    color: root.pomodoro-break ? #ffb4a2 : #e8cc83;
                    font-family: "Segoe UI Variable";
                    font-size: 9px;
                    font-weight: 650;
                    horizontal-alignment: center;
                    vertical-alignment: center;
                }
                pomodoro-touch := TouchArea {
                    mouse-cursor: pointer;
                    clicked => { root.start-pomodoro(); terminal-focus.focus(); }
                }
            }

            Rectangle {
                x: 179px; y: 1px; width: 24px; height: 20px;
                border-radius: 7px;
                background: symbol-menu.pressed
                    ? #29384b
                    : symbol-menu.has-hover ? #172334 : transparent;
                Text {
                    width: 100%; height: 100%; text: "Ω"; color: #8db9bb;
                    font-family: "Segoe UI Variable"; font-size: 15px;
                    horizontal-alignment: center; vertical-alignment: center;
                }
                symbol-menu := TouchArea {
                    mouse-cursor: pointer;
                    clicked => {
                        root.symbols-open = !root.symbols-open;
                    }
                }
            }

            Rectangle {
                x: 206px; y: 1px; width: 24px; height: 20px;
                border-radius: 7px;
                background: fullscreen-touch.pressed
                    ? #29384b
                    : fullscreen-touch.has-hover ? #172334 : transparent;
                Text {
                    width: 100%; height: 100%; text: "⛶"; color: #dfe8ef;
                    font-family: "Segoe UI Variable"; font-size: 15px;
                    horizontal-alignment: center; vertical-alignment: center;
                }
                fullscreen-touch := TouchArea {
                    mouse-cursor: pointer;
                    clicked => { root.toggle-zen(); terminal-focus.focus(); }
                }
            }

            Rectangle {
                x: 233px; y: 0px; width: 31px; height: 22px;
                border-radius: 8px;
                background: close-touch.pressed
                    ? rgb(62, 23, 36)
                    : close-touch.has-hover ? rgb(48, 18, 28) : transparent;
                Path {
                    x: 7px; y: 3px; width: 17px; height: 17px;
                    commands: "M 9 1 L 9 8 M 3.3 3.7 A 7 7 0 1 0 14.7 3.7";
                    stroke: close-touch.has-hover ? #ff5d78 : #ff9fbd;
                    stroke-width: 2px; stroke-line-cap: round;
                }
                close-touch := TouchArea { mouse-cursor: pointer; clicked => { root.close-window(); } }
            }
        }

        symbols-palette := Rectangle {
            visible: root.editor-active && root.symbols-open;
            x: island.x + island.width - self.width;
            y: island.y - self.height - 5px;
            width: 218px;
            height: 62px;
            border-radius: 9px;
            border-width: 1px;
            border-color: #354052;
            background: rgba(10, 13, 20, 0.98);

            Rectangle { x: 7px; y: 6px; width: 26px; height: 23px; border-radius: 5px; background: sym1.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "—"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym1 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("—"); root.symbols-open = false; terminal-focus.focus(); } } }
            Rectangle { x: 37px; y: 6px; width: 26px; height: 23px; border-radius: 5px; background: sym2.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "–"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym2 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("–"); root.symbols-open = false; terminal-focus.focus(); } } }
            Rectangle { x: 67px; y: 6px; width: 26px; height: 23px; border-radius: 5px; background: sym3.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "…"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym3 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("…"); root.symbols-open = false; terminal-focus.focus(); } } }
            Rectangle { x: 97px; y: 6px; width: 26px; height: 23px; border-radius: 5px; background: sym4.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "«"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym4 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("«"); root.symbols-open = false; terminal-focus.focus(); } } }
            Rectangle { x: 127px; y: 6px; width: 26px; height: 23px; border-radius: 5px; background: sym5.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "»"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym5 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("»"); root.symbols-open = false; terminal-focus.focus(); } } }
            Rectangle { x: 157px; y: 6px; width: 26px; height: 23px; border-radius: 5px; background: sym6.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "“"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym6 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("“"); root.symbols-open = false; terminal-focus.focus(); } } }
            Rectangle { x: 187px; y: 6px; width: 24px; height: 23px; border-radius: 5px; background: sym7.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "”"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym7 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("”"); root.symbols-open = false; terminal-focus.focus(); } } }

            Rectangle { x: 7px; y: 33px; width: 26px; height: 23px; border-radius: 5px; background: sym8.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "‘"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym8 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("‘"); root.symbols-open = false; terminal-focus.focus(); } } }
            Rectangle { x: 37px; y: 33px; width: 26px; height: 23px; border-radius: 5px; background: sym9.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "’"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym9 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("’"); root.symbols-open = false; terminal-focus.focus(); } } }
            Rectangle { x: 67px; y: 33px; width: 26px; height: 23px; border-radius: 5px; background: sym10.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "·"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym10 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("·"); root.symbols-open = false; terminal-focus.focus(); } } }
            Rectangle { x: 97px; y: 33px; width: 26px; height: 23px; border-radius: 5px; background: sym11.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "§"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym11 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("§"); root.symbols-open = false; terminal-focus.focus(); } } }
            Rectangle { x: 127px; y: 33px; width: 26px; height: 23px; border-radius: 5px; background: sym12.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "¶"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym12 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("¶"); root.symbols-open = false; terminal-focus.focus(); } } }
            Rectangle { x: 157px; y: 33px; width: 26px; height: 23px; border-radius: 5px; background: sym13.has-hover ? #172334 : transparent; Text { width: 100%; height: 100%; text: "°"; color: #dfe8ef; horizontal-alignment: center; vertical-alignment: center; } sym13 := TouchArea { mouse-cursor: pointer; clicked => { root.insert-symbol("°"); root.symbols-open = false; terminal-focus.focus(); } } }
        }

Rectangle {
  visible: root.pomodoro-prompt;
  x: 0; y: 0; width: 100%; height: 100%;
  background: rgba(8, 10, 14, 0.72);
  Rectangle {
      width: 430px; height: 150px;
      x: (parent.width - self.width) / 2;
      y: (parent.height - self.height) / 2;
      border-radius: 12px;
      background: #171b20;
      border-width: 1px;
      border-color: #5a6570;
      Text {
          x: 20px; y: 18px; width: parent.width - 40px; height: 28px;
          text: "¿INICIAR POMODORO?"; color: #e8cc83;
          font-family: "Segoe UI Variable"; font-size: 16px; font-weight: 700;
          horizontal-alignment: center; vertical-alignment: center;
      }
      Text {
          x: 20px; y: 54px; width: parent.width - 40px; height: 28px;
          text: "25 min escritura · 5 min descanso"; color: #dfe8ef;
          font-family: "Segoe UI Variable"; font-size: 13px;
          horizontal-alignment: center; vertical-alignment: center;
      }
      Text {
          x: 20px; y: 98px; width: parent.width - 40px; height: 28px;
          text: "Enter / F4 iniciar     ·     Esc continuar sin temporizador";
          color: #8db9bb; font-family: "Segoe UI Variable"; font-size: 11px;
          horizontal-alignment: center; vertical-alignment: center;
      }
  }
}
    }
}

#[derive(Clone, Copy)]
struct Rgb(u8, u8, u8);

#[derive(Clone, Copy)]
struct PageVisual {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    margin_left: f32,
    margin_right: f32,
    margin_top: f32,
    margin_bottom: f32,
    zoom: f32,
}

struct Glyph {
    metrics: Metrics,
    alpha: Vec<u8>,
}

#[derive(Clone)]
struct Entry {
    path: PathBuf,
    name: String,
    directory: bool,
    metadata: Option<DocumentMetadata>,
}

struct Launcher {
    cwd: PathBuf,
    entries: Vec<Entry>,
    selected: usize,
    creating: bool,
    creating_folder: bool,
    new_name: String,
    exporting: Option<PathBuf>,
    export_selected: usize,
    project_editing: Option<PathBuf>,
    project_name: String,
    project_chapter: String,
    project_stage: u8,
    workspace_project: Option<String>,
    workspace_selected: usize,
    workspace_detail: bool,
    workspace_row: usize,
    workspace_new: bool,
    workspace_input: String,
    workspace_edit_index: Option<usize>,
    workspace_record_open: bool,
    workspace_field: usize,
    workspace_edit_field: Option<String>,
    workspace_visual: bool,
    workspace_visual_zoom: i32,
    workspace_visual_x: i32,
    workspace_visual_y: i32,
    workspace_create_project: bool,
    workspace_project_picker: bool,
    workspace_project_picker_row: usize,
    workspace_delete_confirm: bool,
    workspace_visual_focus: bool,
    workspace_scene_compact: bool,
    workspace_marker_type: usize,
    message: Option<String>,
}

impl Launcher {
    fn new(cwd: PathBuf) -> Self {
        let mut this = Self {
            cwd,
            entries: Vec::new(),
            selected: 0,
            creating: false,
            creating_folder: false,
            new_name: String::new(),
            exporting: None,
            export_selected: 0,
            project_editing: None,
            project_name: String::new(),
            project_chapter: String::new(),
            project_stage: 0,
            workspace_project: None,
            workspace_selected: 0,
            workspace_detail: false,
            workspace_row: 0,
            workspace_new: false,
            workspace_input: String::new(),
            workspace_edit_index: None,
            workspace_record_open: false,
            workspace_field: 0,
            workspace_edit_field: None,
            workspace_visual: false,
            workspace_visual_zoom: 1,
            workspace_visual_x: 0,
            workspace_visual_y: 0,
            workspace_create_project: false,
            workspace_project_picker: false,
            workspace_project_picker_row: 0,
            workspace_delete_confirm: false,
            workspace_visual_focus: false,
            workspace_scene_compact: false,
            workspace_marker_type: 5,
            message: None,
        };
        this.refresh();
        this
    }

    fn refresh(&mut self) {
        let mut entries = match fs::read_dir(&self.cwd) {
            Ok(read_dir) => read_dir
                .flatten()
                .filter(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    let lower = name.to_ascii_lowercase();
                    !lower.ends_with(".zen.json")
                        && !(lower.starts_with(".zen-project-") && lower.ends_with(".json"))
                })
                .map(|entry| {
                    let path = entry.path();
                    let directory = path.is_dir();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let metadata = document::read_metadata(&path);
                    Entry {
                        path,
                        name,
                        directory,
                        metadata,
                    }
                })
                .collect::<Vec<_>>(),
            Err(error) => {
                self.message = Some(format!("No se pudo leer el directorio: {error}"));
                Vec::new()
            }
        };

        entries.sort_by(|a, b| {
            b.directory
                .cmp(&a.directory)
                .then_with(|| match (&a.metadata, &b.metadata) {
                    (Some(a), Some(b)) => a
                        .project
                        .to_lowercase()
                        .cmp(&b.project.to_lowercase())
                        .then_with(|| a.order.cmp(&b.order))
                        .then_with(|| {
                            a.chapter
                                .unwrap_or(u32::MAX)
                                .cmp(&b.chapter.unwrap_or(u32::MAX))
                        })
                        .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase())),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                })
        });
        self.entries = entries;
        self.selected = self.selected.min(self.entries.len() + 2);
    }

    fn selected_entry(&self) -> Option<&Entry> {
        self.selected
            .checked_sub(3)
            .and_then(|index| self.entries.get(index))
    }
}

#[derive(Clone, Debug)]
struct StyleSnapshot {
    formatting: serde_json::Value,
    page: crate::page::PageProfile,
}

impl StyleSnapshot {
    fn from_document(document: &document::HsstDocument) -> Self {
        Self {
            formatting: document.formatting.clone(),
            page: document.metadata.page,
        }
    }
}

type SemanticReference = (String, String);
type ReferencePicker = (String, Vec<SemanticReference>, usize);

struct TerminalModel {
    parser: vt100::Parser,
    font: Font,
    glyphs: HashMap<(char, u16), Glyph>,
    launcher: Launcher,
    library: LibraryPaths,
    editor: Option<EditorSession>,
    current_file: Option<PathBuf>,
    source_modified: Option<SystemTime>,
    chapter_switch_until: Option<Instant>,
    width: u32,
    height: u32,
    scale: f32,
    dirty: bool,
    splash_active: bool,
    zen_requested: bool,
    pomodoro_requested: bool,
    pomodoro_offer: bool,
    pomodoro_active: bool,
    pomodoro_break: bool,
    pomodoro_deadline: Option<Instant>,
    command_capture: Option<String>,
    page_profile: crate::page::PageProfile,
    pending_style_snapshot: Option<StyleSnapshot>,
    style_undo: Vec<StyleSnapshot>,
    style_redo: Vec<StyleSnapshot>,
    word_count: usize,
    f2_menu_open: bool,
    f2_close_at: Option<Instant>,
    layout_redraw_at: Option<Instant>,
    layout_redraw_passes: u8,
    tabs: Vec<PathBuf>,
    active_tab: usize,
    closed_tabs: Vec<PathBuf>,
    reference_picker: Option<ReferencePicker>,
}

impl TerminalModel {
    fn new(initial: Option<PathBuf>, zen_requested: bool) -> Result<Self> {
        let current = std::env::current_dir()?;
        let library = LibraryPaths::ensure()?;

        let (cwd, file_to_open) = match initial {
            Some(path) if path.is_dir() => {
                let absolute = if path.is_absolute() {
                    path
                } else {
                    current.join(path)
                };
                (absolute, None)
            }
            Some(path) => {
                let absolute = if path.is_absolute() {
                    path
                } else {
                    current.join(path)
                };
                (library.documents.clone(), Some(absolute))
            }
            None => (library.documents.clone(), None),
        };

        let font = Font::from_bytes(FONT_BYTES, FontSettings::default())
            .map_err(|error| anyhow::anyhow!("No se pudo cargar la fuente: {error}"))?;

        let mut this = Self {
            parser: vt100::Parser::new(INITIAL_ROWS, INITIAL_COLS, 2_000),
            font,
            glyphs: HashMap::new(),
            launcher: Launcher::new(cwd),
            library,
            editor: None,
            current_file: None,
            source_modified: None,
            chapter_switch_until: None,
            width: 980,
            height: 680,
            scale: 1.0,
            dirty: true,
            splash_active: file_to_open.is_none(),
            zen_requested,
            pomodoro_requested: false,
            pomodoro_offer: false,
            pomodoro_active: false,
            pomodoro_break: false,
            pomodoro_deadline: None,
            command_capture: None,
            page_profile: crate::page::PageProfile::default(),
            pending_style_snapshot: None,
            style_undo: Vec::new(),
            style_redo: Vec::new(),
            word_count: 0,
            f2_menu_open: false,
            f2_close_at: None,
            layout_redraw_at: None,
            layout_redraw_passes: 0,
            tabs: Vec::new(),
            active_tab: 0,
            closed_tabs: Vec::new(),
            reference_picker: None,
        };

        if let Some(file) = file_to_open {
            let direct_file = if file
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("docx"))
            {
                document::import_to_native(&file, &this.library.documents)
                    .with_context(|| format!("No se pudo importar {}", file.display()))?
            } else {
                file
            };
            this.open_editor(direct_file)?;
        } else {
            this.render_splash();
        }
        Ok(this)
    }

    fn zen_engaged(&self) -> bool {
        self.zen_requested && self.editor.is_some()
    }

    fn workspace_overlay_active(&self) -> bool {
        self.editor.is_some()
            && (self.launcher.workspace_project.is_some()
                || self.launcher.workspace_project_picker
                || self.launcher.workspace_create_project)
    }

    fn open_workspace_overlay(&mut self) {
        if self.editor.is_none() {
            return;
        }
        let selected_project = self
            .current_file
            .as_ref()
            .and_then(|path| document::read_metadata(path))
            .map(|metadata| metadata.project.trim().to_owned())
            .filter(|project| !project.is_empty());

        self.launcher.workspace_selected = 0;
        self.launcher.workspace_detail = false;
        self.launcher.workspace_row = 0;
        self.launcher.workspace_record_open = false;
        self.launcher.workspace_visual = false;
        self.launcher.workspace_new = false;
        self.launcher.workspace_input.clear();
        self.launcher.message = None;

        if let Some(project) = selected_project {
            self.launcher.workspace_project = Some(project);
            self.launcher.workspace_project_picker = false;
        } else {
            self.launcher.workspace_project = None;
            self.launcher.workspace_project_picker = true;
            self.launcher.workspace_project_picker_row = 0;
        }

        self.reset_parser();
        self.render_launcher();
        self.glyphs.clear();
        self.dirty = true;
    }

    fn restore_editor_after_workspace(&mut self) {
        self.reset_parser();
        if let Some(editor) = self.editor.as_mut() {
            let _ = editor.force_terminal_redraw();
        }
        self.layout_redraw_passes = self.layout_redraw_passes.max(2);
        self.layout_redraw_at = Some(Instant::now() + Duration::from_millis(70));
        self.glyphs.clear();
        self.dirty = true;
    }

    fn toggle_editor_zen(&mut self) {
        if self.editor.is_some() {
            self.zen_requested = !self.zen_requested;
            self.layout_redraw_passes = 5;
            self.layout_redraw_at = Some(Instant::now() + Duration::from_millis(70));
            self.dirty = true;
            self.glyphs.clear();
        }
    }

    fn start_pomodoro(&mut self) {
        if self.pomodoro_active {
            self.pomodoro_offer = false;
            return;
        }
        if self.editor.is_none() {
            self.pomodoro_requested = true;
            self.pomodoro_offer = false;
            self.dirty = true;
            return;
        }
        self.pomodoro_requested = false;
        self.pomodoro_offer = false;
        self.pomodoro_active = true;
        self.pomodoro_break = false;
        self.pomodoro_deadline = Some(Instant::now() + Duration::from_secs(POMODORO_WRITE_SECS));
        if let Some(editor) = self.editor.as_ref() {
            let _ = editor.send_command(":theme helix-sst-zen");
        }
        self.dirty = true;
    }

    fn dismiss_pomodoro_offer(&mut self) {
        self.pomodoro_offer = false;
    }

    fn pomodoro_label(&self) -> String {
        if !self.pomodoro_active {
            return String::new();
        }
        let remaining = self
            .pomodoro_deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()).as_secs())
            .unwrap_or(0);
        let minutes = remaining / 60;
        let seconds = remaining % 60;
        let phase = if self.pomodoro_break {
            "DESCANSO"
        } else {
            "ESCRITURA"
        };
        format!("{phase} {minutes:02}:{seconds:02}")
    }

    fn begin_pomodoro_break(&mut self) {
        self.pomodoro_break = true;
        self.pomodoro_deadline = Some(Instant::now() + Duration::from_secs(POMODORO_BREAK_SECS));
        self.command_capture = None;
        if let Some(editor) = self.editor.as_ref() {
            let win32 = editor.win32_input();
            let _ = editor.send_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), win32);
            let _ = editor.send_command(":theme helix-sst-break");
        }
        self.dirty = true;
    }

    fn begin_pomodoro_writing(&mut self) {
        self.pomodoro_break = false;
        self.pomodoro_deadline = Some(Instant::now() + Duration::from_secs(POMODORO_WRITE_SECS));
        if let Some(editor) = self.editor.as_ref() {
            let _ = editor.send_command(":theme helix-sst-zen");
        }
        self.dirty = true;
    }

    fn update_pomodoro(&mut self) {
        if !self.pomodoro_active {
            return;
        }
        let Some(deadline) = self.pomodoro_deadline else {
            return;
        };
        if Instant::now() < deadline {
            return;
        }
        if self.pomodoro_break {
            self.begin_pomodoro_writing();
        } else {
            self.begin_pomodoro_break();
        }
    }

    fn capture_pd_command(&mut self, key: KeyEvent) -> bool {
        if self.command_capture.is_none() {
            if key.code == KeyCode::Char(':')
                && key.modifiers.is_empty()
                && self.helix_is_normal_mode()
            {
                self.command_capture = Some(String::new());
            }
            return false;
        }
        match key.code {
            KeyCode::Enter => {
                let is_pd = self
                    .command_capture
                    .as_deref()
                    .is_some_and(|command| command.trim().eq_ignore_ascii_case("pd"));
                self.command_capture = None;
                if is_pd {
                    if let Some(editor) = self.editor.as_ref() {
                        let _ = editor.send_key(
                            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                            editor.win32_input(),
                        );
                    }
                    self.start_pomodoro();
                    return true;
                }
            }
            KeyCode::Esc => self.command_capture = None,
            KeyCode::Backspace => {
                if let Some(command) = self.command_capture.as_mut() {
                    command.pop();
                }
            }
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                if let Some(command) = self.command_capture.as_mut() {
                    command.push(ch);
                }
            }
            _ => {}
        }
        false
    }
    fn page_visual(&self) -> Option<PageVisual> {
        None
    }

    fn geometry(&self) -> (f32, f32, f32, f32) {
        let scale = self.scale.max(0.5);
        if let Some(page) = self.page_visual() {
            let cell_width = (CELL_WIDTH * scale * page.zoom).max(1.0);
            let cell_height = (CELL_HEIGHT * scale * page.zoom).max(1.0);
            return (
                (page.x + page.margin_left).round(),
                (page.y + page.margin_top).round(),
                cell_width,
                cell_height,
            );
        }

        let left_pad = (PAD_X * scale).round();
        let top_pad = (PAD_Y * scale).round();
        let cell_width = (CELL_WIDTH * scale).round().max(1.0);
        let cell_height = (CELL_HEIGHT * scale).round().max(1.0);
        (left_pad, top_pad, cell_width, cell_height)
    }

    fn terminal_size(&self) -> (u16, u16) {
        let (left_pad, top_pad, cell_width, cell_height) = self.geometry();
        if let Some(page) = self.page_visual() {
            let printable_width =
                (page.width - page.margin_left - page.margin_right).max(cell_width * 24.0);
            let cols = (printable_width / cell_width).floor().clamp(24.0, 220.0) as u16;
            let page_bottom = page.y + page.height - page.margin_bottom;
            let visible_bottom = page_bottom.min(self.height as f32 - PAD_Y * self.scale.max(0.5));
            let rows = ((visible_bottom - top_pad).max(cell_height * 8.0) / cell_height)
                .floor()
                .clamp(8.0, 160.0) as u16;
            return (cols, rows);
        }

        let cols = (((self.width as f32 - left_pad * 2.0) / cell_width).floor() as i32)
            .clamp(20, 300) as u16;
        let bottom_pad = if self.editor.is_some() {
            24.0 * self.scale.max(0.5)
        } else {
            0.0
        };
        let rows = (((self.height as f32 - top_pad - bottom_pad) / cell_height).floor() as i32)
            .clamp(8, 160) as u16;
        (cols, rows)
    }

    fn resize(&mut self, width: u32, height: u32, scale: f32) {
        let width = width.max(1);
        let height = height.max(1);
        let scale = scale.max(0.5);
        if self.width == width && self.height == height && (self.scale - scale).abs() < f32::EPSILON
        {
            return;
        }

        self.width = width;
        self.height = height;
        self.scale = scale;

        let (cols, rows) = self.terminal_size();
        if self.parser.screen().size() != (rows, cols) {
            self.parser.screen_mut().set_size(rows, cols);
            if let Some(editor) = self.editor.as_mut() {
                if let Err(error) = editor.resize(cols, rows) {
                    self.launcher.message =
                        Some(format!("No se pudo redimensionar Helix: {error}"));
                } else {
                    self.layout_redraw_passes = self.layout_redraw_passes.max(3);
                    self.layout_redraw_at = Some(Instant::now() + Duration::from_millis(70));
                }
            } else if self.splash_active {
                self.render_splash();
            } else {
                self.render_launcher();
            }
        }

        self.glyphs.clear();
        self.dirty = true;
    }

    fn render_splash(&mut self) {
        let (cols, rows) = self.terminal_size();
        let width = cols as usize;
        let frame_width = width.saturating_sub(12).clamp(42, 72);
        let inner_width = frame_width.saturating_sub(2);
        let top_blank = (rows as usize).saturating_sub(11) / 3;

        let mut out = String::from("\x1b[2J\x1b[H\x1b[?25l");
        for _ in 0..top_blank {
            push_line(&mut out, "");
        }

        push_line(
            &mut out,
            &format!(
                "{}╭{}╮",
                " ".repeat((width.saturating_sub(frame_width)) / 2),
                "─".repeat(inner_width)
            ),
        );
        push_line(
            &mut out,
            &centered_frame_line(
                "\x1b[1;38;5;222m██  ZEN EDITOR  ██\x1b[0m",
                width,
                frame_width,
            ),
        );
        push_line(
            &mut out,
            &centered_frame_line(
                &format!("\x1b[38;5;109mZEN EDITOR SYSTEM · v{APP_VERSION}\x1b[0m"),
                width,
                frame_width,
            ),
        );
        push_line(&mut out, &centered_frame_line("", width, frame_width));
        push_line(
            &mut out,
            &centered_frame_line(
                "\x1b[38;5;250mWRITE  ·  EDIT  ·  FOCUS\x1b[0m",
                width,
                frame_width,
            ),
        );
        push_line(
            &mut out,
            &centered_frame_line(
                "\x1b[38;5;244msemigraphic console subsystem\x1b[0m",
                width,
                frame_width,
            ),
        );
        push_line(&mut out, &centered_frame_line("", width, frame_width));
        push_line(
            &mut out,
            &centered_frame_line(
                "\x1b[38;5;244mpresiona cualquier tecla para continuar\x1b[0m",
                width,
                frame_width,
            ),
        );
        push_last_line(
            &mut out,
            &format!(
                "{}╰{}╯",
                " ".repeat((width.saturating_sub(frame_width)) / 2),
                "─".repeat(inner_width)
            ),
        );

        self.parser.process(out.as_bytes());
        self.dirty = true;
    }

    fn finish_splash(&mut self) {
        if !self.splash_active {
            return;
        }
        self.splash_active = false;
        self.reset_parser();
        self.render_launcher();
    }

    fn reset_parser(&mut self) {
        let (cols, rows) = self.terminal_size();
        self.parser = vt100::Parser::new(rows, cols, 2_000);
    }

    fn current_style_snapshot(&self) -> Option<StyleSnapshot> {
        let path = self.current_file.as_ref()?;
        if !document::is_native_path(path) {
            return None;
        }
        document::read(path)
            .ok()
            .map(|document| StyleSnapshot::from_document(&document))
    }

    fn restore_style_snapshot(&mut self, snapshot: StyleSnapshot, redo: bool) -> bool {
        let Some(path) = self.current_file.clone() else {
            return false;
        };
        if !document::is_native_path(&path) {
            return false;
        }
        let Ok(mut current_document) = document::read(&path) else {
            return false;
        };
        let current = StyleSnapshot::from_document(&current_document);
        current_document.formatting = snapshot.formatting.clone();
        current_document.metadata.page = snapshot.page;
        if document::write(&path, &current_document).is_err() {
            return false;
        }
        if redo {
            self.style_undo.push(current);
        } else {
            self.style_redo.push(current);
        }
        self.page_profile = snapshot.page;
        self.source_modified = fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok();
        self.pending_style_snapshot = None;
        self.dirty = true;
        true
    }

    fn undo_style_change(&mut self) -> bool {
        if self.helix_is_modified() {
            return false;
        }
        let Some(snapshot) = self.style_undo.pop() else {
            return false;
        };
        if self.restore_style_snapshot(snapshot.clone(), false) {
            true
        } else {
            self.style_undo.push(snapshot);
            false
        }
    }

    fn redo_style_change(&mut self) -> bool {
        if self.helix_is_modified() {
            return false;
        }
        let Some(snapshot) = self.style_redo.pop() else {
            return false;
        };
        if self.restore_style_snapshot(snapshot.clone(), true) {
            true
        } else {
            self.style_redo.push(snapshot);
            false
        }
    }

    fn open_editor(&mut self, file: PathBuf) -> Result<()> {
        let previous_file = self.current_file.clone();
        let previous_page = self.page_profile;
        self.current_file = Some(file.clone());
        self.source_modified = fs::metadata(&file)
            .and_then(|metadata| metadata.modified())
            .ok();
        self.page_profile = document::read_metadata(&file)
            .map(|metadata| metadata.page)
            .unwrap_or_default();
        self.word_count = document::read(&file)
            .map(|document| document.body.split_whitespace().count())
            .unwrap_or_else(|_| {
                fs::read_to_string(&file)
                    .map(|text| text.split_whitespace().count())
                    .unwrap_or(0)
            });
        let (cols, rows) = self.terminal_size();
        let session = match EditorSession::start(&file, cols, rows)
            .with_context(|| format!("No se pudo abrir {}", file.display()))
        {
            Ok(session) => session,
            Err(error) => {
                self.current_file = previous_file;
                self.page_profile = previous_page;
                return Err(error);
            }
        };

        match format::ensure_theme() {
            Ok(_) => {
                let _ = session.send_command(":theme helix-sst-zen");
            }
            Err(error) => {
                self.launcher.message = Some(format!(
                    "No se pudo preparar el tema de Zen Editor: {error}"
                ));
            }
        }

        self.reset_parser();
        self.chapter_switch_until = None;
        self.editor = Some(session);
        self.tabs.clear();
        self.tabs.push(file.clone());
        self.active_tab = 0;
        self.pomodoro_offer = false;
        self.pomodoro_active = false;
        self.pomodoro_break = false;
        self.pomodoro_deadline = None;
        self.command_capture = None;
        self.pending_style_snapshot = None;
        self.style_undo.clear();
        self.style_redo.clear();
        self.f2_menu_open = false;
        self.f2_close_at = None;
        if self.pomodoro_requested {
            self.start_pomodoro();
        }
        self.glyphs.clear();
        self.dirty = true;
        Ok(())
    }

    fn track_tab(&mut self, path: PathBuf) {
        if let Some(index) = self
            .tabs
            .iter()
            .position(|tab| paths_equivalent(tab, &path))
        {
            self.active_tab = index;
        } else {
            self.tabs.push(path);
            self.active_tab = self.tabs.len().saturating_sub(1);
        }
    }

    fn load_source_state(&mut self, file: &Path) {
        self.current_file = Some(file.to_path_buf());
        self.source_modified = fs::metadata(file)
            .and_then(|metadata| metadata.modified())
            .ok();
        self.page_profile = document::read_metadata(file)
            .map(|metadata| metadata.page)
            .unwrap_or_default();
        self.word_count = document::read(file)
            .map(|document| document.body.split_whitespace().count())
            .unwrap_or_else(|_| {
                fs::read_to_string(file)
                    .map(|text| text.split_whitespace().count())
                    .unwrap_or(0)
            });
        self.pending_style_snapshot = None;
        self.style_undo.clear();
        self.style_redo.clear();
    }

    fn open_in_tab(&mut self, file: PathBuf) -> Result<()> {
        if self.editor.is_none() {
            return self.open_editor(file);
        }
        if let Some(editor) = self.editor.as_mut() {
            let _ = editor.flush_native();
            editor.open_source(&file)?;
        }
        self.load_source_state(&file);
        self.track_tab(file);
        self.reset_parser();
        if let Some(editor) = self.editor.as_mut() {
            let _ = editor.force_terminal_redraw();
        }
        self.layout_redraw_at = Some(Instant::now() + Duration::from_millis(140));
        self.glyphs.clear();
        self.dirty = true;
        Ok(())
    }

    fn activate_tab(&mut self, index: usize) -> Result<()> {
        if index >= self.tabs.len() || index == self.active_tab {
            return Ok(());
        }
        let file = self.tabs[index].clone();
        if let Some(editor) = self.editor.as_mut() {
            let _ = editor.flush_native();
            editor.open_source(&file)?;
        }
        self.active_tab = index;
        self.load_source_state(&file);
        self.reset_parser();
        if let Some(editor) = self.editor.as_mut() {
            let _ = editor.force_terminal_redraw();
        }
        self.layout_redraw_at = Some(Instant::now() + Duration::from_millis(140));
        self.glyphs.clear();
        self.dirty = true;
        Ok(())
    }

    fn close_current_tab(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let index = self.active_tab.min(self.tabs.len() - 1);
        let closed = self.tabs.remove(index);
        self.closed_tabs.push(closed);
        if self.tabs.is_empty() {
            if let Some(editor) = self.editor.as_mut() {
                let _ = editor.send_command(":write");
                std::thread::sleep(Duration::from_millis(35));
                let _ = editor.flush_native();
                let _ = editor.send_command(":quit-all!");
            }
            self.zen_requested = false;
            self.editor = None;
            self.current_file = None;
            self.source_modified = None;
            self.page_profile = crate::page::PageProfile::default();
            self.chapter_switch_until = None;
            self.pomodoro_offer = false;
            self.pomodoro_active = false;
            self.pomodoro_break = false;
            self.pomodoro_deadline = None;
            self.command_capture = None;
            self.word_count = 0;
            self.active_tab = 0;
            self.f2_menu_open = false;
            self.f2_close_at = None;
            self.layout_redraw_at = None;
            self.layout_redraw_passes = 0;
            self.launcher.refresh();
            self.reset_parser();
            self.render_launcher();
            self.glyphs.clear();
            self.dirty = true;
            return;
        }
        let next = index.min(self.tabs.len() - 1);
        self.active_tab = usize::MAX;
        let _ = self.activate_tab(next);
    }

    fn cycle_tab(&mut self, backwards: bool) {
        if self.tabs.len() < 2 {
            return;
        }
        let next = if backwards {
            if self.active_tab == 0 {
                self.tabs.len() - 1
            } else {
                self.active_tab - 1
            }
        } else {
            (self.active_tab + 1) % self.tabs.len()
        };
        let _ = self.activate_tab(next);
    }

    fn move_current_tab(&mut self, backwards: bool) {
        if self.tabs.len() < 2 || self.active_tab >= self.tabs.len() {
            return;
        }
        let target = if backwards {
            self.active_tab.saturating_sub(1)
        } else {
            (self.active_tab + 1).min(self.tabs.len() - 1)
        };
        if target == self.active_tab {
            return;
        }
        self.tabs.swap(self.active_tab, target);
        self.active_tab = target;
        self.glyphs.clear();
        self.dirty = true;
    }

    fn insert_symbol(&mut self, symbol: &str) {
        if self.pomodoro_break || symbol.is_empty() {
            return;
        }
        let ensure_insert = !self.helix_is_insert_mode();
        if let Some(editor) = self.editor.as_ref()
            && let Err(error) = editor.paste(symbol, ensure_insert, self.page_wrap_columns())
        {
            self.launcher.message = Some(format!("No se pudo insertar símbolo: {error}"));
        }
    }

    fn tick(&mut self) {
        if self.splash_active {
            return;
        }
        self.update_pomodoro();
        if self.workspace_overlay_active() || self.reference_picker.is_some() {
            return;
        }
        let mut finished = false;

        if self
            .f2_close_at
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.f2_close_at = None;
            self.f2_menu_open = false;
            if let Some(editor) = self.editor.as_ref()
                && let Err(error) = editor.finish_formatting_action()
            {
                self.launcher.message = Some(format!(
                    "No se pudo cerrar F2 y volver a escritura: {error}"
                ));
            }
            // Keep the live VT parser intact. Helix repaints into the existing
            // terminal state; recreating the parser here loses unchanged cells and
            // produces stale gutters/EOF markers after transient menus.
            if let Some(editor) = self.editor.as_mut()
                && let Err(error) = editor.force_terminal_redraw()
            {
                self.launcher.message = Some(format!("No se pudo repintar Helix: {error}"));
            }
            self.layout_redraw_passes = self.layout_redraw_passes.max(2);
            self.layout_redraw_at = Some(Instant::now() + Duration::from_millis(70));
            self.dirty = true;
        }

        if self
            .layout_redraw_at
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.layout_redraw_at = None;
            let (cols, rows) = self.terminal_size();
            // Preserve the accumulated VT state while resizing. A PTY resize makes
            // Helix redraw/reflow; resetting our parser in the middle of that redraw
            // causes partially blank/stale rows.
            self.parser.screen_mut().set_size(rows, cols);
            if let Some(editor) = self.editor.as_mut()
                && let Err(error) = editor
                    .resize(cols, rows)
                    .and_then(|_| editor.force_terminal_redraw())
            {
                self.launcher.message = Some(format!(
                    "No se pudo reajustar Helix al tamaño de la ventana: {error}"
                ));
            }
            if self.layout_redraw_passes > 0 {
                self.layout_redraw_passes -= 1;
            }
            if self.layout_redraw_passes > 0 {
                self.layout_redraw_at = Some(Instant::now() + Duration::from_millis(90));
            }
            self.glyphs.clear();
            self.dirty = true;
        }

        let current_source = self.current_file.clone();
        if let Some(editor) = self.editor.as_mut() {
            let _ = editor.settle_startup_language();
            let body_changed = match editor.sync_native() {
                Ok(changed) => changed,
                Err(error) => {
                    self.launcher.message =
                        Some(format!("No se pudo sincronizar el documento: {error}"));
                    false
                }
            };
            if let Some(source) = current_source.as_ref() {
                let modified = fs::metadata(source)
                    .and_then(|metadata| metadata.modified())
                    .ok();
                if body_changed {
                    self.source_modified = modified;
                    if let Ok(document) = document::read(source) {
                        self.word_count = document.body.split_whitespace().count();
                    }
                    self.pending_style_snapshot = None;
                    self.style_undo.clear();
                    self.style_redo.clear();
                } else if modified.is_some() && modified != self.source_modified {
                    self.source_modified = modified;
                    if let Ok(changed_document) = document::read(source) {
                        self.page_profile = changed_document.metadata.page;
                        if let Some(before) = self.pending_style_snapshot.take() {
                            let after = StyleSnapshot::from_document(&changed_document);
                            if before.formatting != after.formatting || before.page != after.page {
                                self.style_undo.push(before);
                                self.style_redo.clear();
                            }
                        }
                    }
                    // F2 may change formatting.json or page metadata without terminal text.
                    self.dirty = true;
                    if let Err(error) = editor.refresh_after_formatting() {
                        self.launcher.message =
                            Some(format!("No se pudo refrescar el formato: {error}"));
                    }
                }
            }

            while let Some(result) = editor.try_output() {
                match result {
                    Ok(bytes) => {
                        let bytes = editor.normalize_output(&bytes);
                        self.parser.process(&bytes);
                        self.dirty = true;
                    }
                    Err(error) => {
                        self.launcher.message = Some(format!("Error leyendo Helix: {error}"));
                        finished = true;
                        break;
                    }
                }
            }
            if editor.exit_status().is_some() {
                finished = true;
            }
        }

        if finished {
            if let Some(editor) = self.editor.as_mut() {
                let _ = editor.flush_native();
            }
            self.zen_requested = false;
            self.editor = None;
            self.current_file = None;
            self.source_modified = None;
            self.page_profile = crate::page::PageProfile::default();
            self.chapter_switch_until = None;
            self.pomodoro_offer = false;
            self.pomodoro_active = false;
            self.pomodoro_break = false;
            self.pomodoro_deadline = None;
            self.command_capture = None;
            self.word_count = 0;
            self.tabs.clear();
            self.active_tab = 0;
            self.f2_menu_open = false;
            self.f2_close_at = None;
            self.layout_redraw_at = None;
            self.layout_redraw_passes = 0;
            self.splash_active = false;
            self.launcher.refresh();
            self.reset_parser();
            self.render_launcher();
            self.glyphs.clear();
            self.dirty = true;
        }
    }

    fn key_event(&mut self, key: KeyEvent) {
        if self.splash_active {
            self.finish_splash();
            return;
        }
        if self.editor.is_some() {
            self.editor_key(key);
        } else {
            self.launcher_key(key);
        }
    }

    fn editor_key(&mut self, key: KeyEvent) {
        if self.workspace_overlay_active() {
            let overlay_was_active = self.workspace_overlay_active();
            self.launcher_key(key);
            if overlay_was_active && !self.workspace_overlay_active() {
                self.restore_editor_after_workspace();
            } else if self.workspace_overlay_active() {
                self.render_launcher();
            }
            return;
        }

        if key.code == KeyCode::F(6) && key.modifiers.is_empty() {
            self.open_workspace_overlay();
            return;
        }

        if let Some((project, rows, selected)) = self.reference_picker.clone() {
            match key.code {
                KeyCode::Esc => {
                    self.reference_picker = None;
                    self.reset_parser();
                    if let Some(editor) = self.editor.as_mut() {
                        let _ = editor.force_terminal_redraw();
                    }
                }
                KeyCode::Up => {
                    self.reference_picker = Some((project, rows, selected.saturating_sub(1)));
                    self.render_reference_picker();
                }
                KeyCode::Down => {
                    self.reference_picker = Some((
                        project,
                        rows.clone(),
                        (selected + 1).min(rows.len().saturating_sub(1)),
                    ));
                    self.render_reference_picker();
                }
                KeyCode::Enter => {
                    if let Some((id, label)) = rows.get(selected) {
                        let marker = format!("[[ref:{id}|{label}]]");
                        self.reference_picker = None;
                        self.reset_parser();
                        if let Some(editor) = self.editor.as_mut() {
                            let _ = editor.force_terminal_redraw();
                        }
                        self.insert_symbol(&marker);
                    }
                }
                _ => {}
            }
            self.dirty = true;
            return;
        }
        // F2 is a transient Helix code-action menu. Once the user confirms an
        // entry, send Enter to Helix first and close the popup shortly after,
        // independent of file timestamp changes. This also clears SELECT mode
        // and returns to INSERT so the next printable key is actual text.
        if self.f2_menu_open {
            if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                if let Some(editor) = self.editor.as_ref() {
                    let _ = editor.send_key(key, editor.win32_input());
                }
                self.f2_close_at = Some(Instant::now() + Duration::from_millis(120));
                return;
            }
            if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                self.f2_menu_open = false;
                self.f2_close_at = None;
            }
        }
        if self.pomodoro_offer {
            match key.code {
                KeyCode::Enter
                | KeyCode::F(4)
                | KeyCode::Char('s')
                | KeyCode::Char('S')
                | KeyCode::Char('y')
                | KeyCode::Char('Y') => self.start_pomodoro(),
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.dismiss_pomodoro_offer()
                }
                _ => {}
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && key.modifiers.contains(KeyModifiers::SHIFT)
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        {
            self.move_current_tab(key.code == KeyCode::PageUp);
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Tab {
            self.cycle_tab(key.modifiers.contains(KeyModifiers::SHIFT));
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && key.modifiers.contains(KeyModifiers::SHIFT)
            && matches!(key.code, KeyCode::Char('t') | KeyCode::Char('T'))
        {
            if let Some(path) = self.closed_tabs.pop() {
                let _ = self.open_in_tab(path);
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::SHIFT)
            && matches!(key.code, KeyCode::Char('t') | KeyCode::Char('T'))
        {
            if let Some(path) = rfd::FileDialog::new()
                .add_filter("Documentos", &["txt", "hsst"])
                .pick_file()
                && let Err(error) = self.open_in_tab(path)
            {
                self.launcher.message = Some(format!("No se pudo abrir pestaña: {error}"));
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('w') | KeyCode::Char('W'))
        {
            self.close_current_tab();
            return;
        }

        if key.code == KeyCode::F(3) && key.modifiers.is_empty() {
            if let Some(current) = self
                .current_file
                .as_ref()
                .and_then(|path| document::read_metadata(path))
                && !current.project.trim().is_empty()
                && let Ok(workspace) = world::ProjectWorkspace::load_or_create(
                    &self.library.documents,
                    &current.project,
                )
            {
                let refs = workspace.semantic_references();
                if refs.is_empty() {
                    self.launcher.message =
                        Some("El proyecto no tiene referencias semánticas.".into());
                } else {
                    self.reference_picker = Some((current.project, refs, 0));
                    self.render_reference_picker();
                }
            }
            return;
        }
        if key.code == KeyCode::F(11) && key.modifiers.is_empty() {
            self.toggle_editor_zen();
            return;
        }
        if key.code == KeyCode::F(4) && key.modifiers.is_empty() {
            self.start_pomodoro();
            return;
        }
        if key.code == KeyCode::F(2) && key.modifiers.is_empty() {
            let native = self
                .current_file
                .as_ref()
                .is_some_and(|path| document::is_native_path(path));
            let pending_style_snapshot = native.then(|| self.current_style_snapshot());
            if let Some(editor) = self.editor.as_mut() {
                if native {
                    // Helix edits a clean shadow file for native TXT/HSST documents.
                    // Persist that live buffer and copy it back before asking the LSP
                    // to mutate sidecar/container formatting. Otherwise F2 can act on
                    // stale source offsets and appear to do nothing.
                    if let Err(error) = editor.save_buffer_for_formatting() {
                        self.launcher.message =
                            Some(format!("No se pudo guardar antes de F2: {error}"));
                        return;
                    }
                    let mut synced = false;
                    for _ in 0..20 {
                        std::thread::sleep(Duration::from_millis(10));
                        match editor.sync_native() {
                            Ok(true) => {
                                synced = true;
                                break;
                            }
                            Ok(false) => {}
                            Err(error) => {
                                self.launcher.message = Some(format!(
                                    "No se pudo sincronizar el documento antes de F2: {error}"
                                ));
                                return;
                            }
                        }
                    }
                    if synced && let Some(source) = self.current_file.as_ref() {
                        self.source_modified = fs::metadata(source)
                            .and_then(|metadata| metadata.modified())
                            .ok();
                    }
                }
                if let Some(snapshot) = pending_style_snapshot {
                    self.pending_style_snapshot = snapshot;
                }
                let _ = editor.send_key(key, editor.win32_input());
                self.f2_menu_open = true;
                self.f2_close_at = None;
            }
            return;
        }
        if self.capture_pd_command(key) {
            return;
        }
        if self.pomodoro_break {
            if key.modifiers.is_empty()
                && matches!(
                    key.code,
                    KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::Up
                        | KeyCode::Down
                        | KeyCode::PageUp
                        | KeyCode::PageDown
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Esc
                )
                && let Some(editor) = self.editor.as_ref()
            {
                let _ = editor.send_key(key, editor.win32_input());
            }
            return;
        }
        if self.try_continue_to_previous_chapter(key) || self.try_continue_to_next_chapter(key) {
            return;
        }
        let zen_toggle = matches!(key.code, KeyCode::Char('z') | KeyCode::Char('Z'))
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && self.helix_is_normal_mode();
        if zen_toggle {
            self.toggle_editor_zen();
            return;
        }

        let ctrl_z = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('z') | KeyCode::Char('Z'));
        let ctrl_y = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y'));
        let ctrl_shift_z = ctrl_z && key.modifiers.contains(KeyModifiers::SHIFT);
        if ctrl_shift_z || ctrl_y {
            if self.redo_style_change() {
                return;
            }
            if let Some(editor) = self.editor.as_ref() {
                let _ = editor.send_key(
                    KeyEvent::new(KeyCode::F(18), KeyModifiers::NONE),
                    editor.win32_input(),
                );
                self.layout_redraw_passes = 1;
                self.layout_redraw_at = Some(Instant::now() + Duration::from_millis(55));
                self.dirty = true;
            }
            return;
        }
        if ctrl_z {
            if self.undo_style_change() {
                return;
            }
            if let Some(editor) = self.editor.as_ref() {
                let _ = editor.send_key(
                    KeyEvent::new(KeyCode::F(17), KeyModifiers::NONE),
                    editor.win32_input(),
                );
                self.layout_redraw_passes = 1;
                self.layout_redraw_at = Some(Instant::now() + Duration::from_millis(55));
                self.dirty = true;
            }
            return;
        }

        if self.helix_is_select_mode()
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && let Some(editor) = self.editor.as_ref()
        {
            let win32 = editor.win32_input();
            match key.code {
                KeyCode::Char(_) | KeyCode::Enter | KeyCode::Tab => {
                    let _ =
                        editor.send_key(KeyEvent::new(KeyCode::F(22), KeyModifiers::NONE), win32);
                    let _ = editor.send_key(key, win32);
                    return;
                }
                KeyCode::Backspace | KeyCode::Delete => {
                    let _ =
                        editor.send_key(KeyEvent::new(KeyCode::F(22), KeyModifiers::NONE), win32);
                    return;
                }
                _ => {}
            }
        }

        let ctrl_v = key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'));
        if ctrl_v {
            let replacing_selection = self.helix_is_select_mode();
            let ensure_insert = !self.helix_is_insert_mode();
            if let Ok(mut clipboard) = arboard::Clipboard::new()
                && let Ok(text) = clipboard.get_text()
                && let Some(editor) = self.editor.as_ref()
            {
                if replacing_selection {
                    let _ = editor.send_key(
                        KeyEvent::new(KeyCode::F(22), KeyModifiers::NONE),
                        editor.win32_input(),
                    );
                }
                let _ = editor.paste(&text, ensure_insert, self.page_wrap_columns());
            }
            return;
        }

        if self.hard_wrap_typing_if_needed(key) {
            return;
        }

        if let Some(editor) = self.editor.as_ref() {
            if let Some(code) = bridged_editor_shortcut(key) {
                let internal = KeyEvent::new(code, KeyModifiers::NONE);
                let _ = editor.send_key(internal, editor.win32_input());
                return;
            }
            // Normal Enter/Esc must remain normal editor input. Scheduling a forced
            // terminal rebuild after every Enter was racing Helix's incremental
            // paint and is the source of the apparently random visual corruption.
            let _ = editor.send_key(key, editor.win32_input());
        }
    }

    fn try_continue_to_previous_chapter(&mut self, key: KeyEvent) -> bool {
        if key.code != KeyCode::Up
            || !key.modifiers.is_empty()
            || !self.helix_is_normal_mode()
            || self.helix_is_modified()
            || self
                .chapter_switch_until
                .is_some_and(|until| Instant::now() < until)
        {
            return false;
        }

        let Some(current) = self.current_file.clone() else {
            return false;
        };
        let Some(metadata) = document::read_metadata(&current) else {
            return false;
        };
        if !metadata.kind.eq_ignore_ascii_case("chapter")
            || metadata.chapter.is_none()
            || metadata.project.trim().is_empty()
            || self.helix_current_line().unwrap_or(usize::MAX) > 1
        {
            return false;
        }

        if let Some(editor) = self.editor.as_mut() {
            let _ = editor.flush_native();
        }
        let Ok(chapters) = document::project_chapters(&self.library.documents, &metadata.project)
        else {
            return false;
        };
        let Some(index) = chapters
            .iter()
            .position(|(path, _)| paths_equivalent(path, &current))
        else {
            return false;
        };
        let Some((previous, previous_metadata)) =
            index.checked_sub(1).and_then(|index| chapters.get(index))
        else {
            return false;
        };
        let Ok(previous_document) = document::read(previous) else {
            return false;
        };
        let last_line = previous_document
            .body
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1;
        let Some(editor) = self.editor.as_mut() else {
            return false;
        };
        if editor.open_source(previous).is_err()
            || editor.send_command(&format!(":goto {last_line}")).is_err()
        {
            return false;
        }

        self.current_file = Some(previous.clone());
        self.track_tab(previous.clone());
        self.source_modified = fs::metadata(previous)
            .and_then(|metadata| metadata.modified())
            .ok();
        self.page_profile = previous_metadata.page;
        self.word_count = previous_document.body.split_whitespace().count();
        let (cols, rows) = self.terminal_size();
        self.parser.screen_mut().set_size(rows, cols);
        if let Some(editor) = self.editor.as_mut() {
            let _ = editor.resize(cols, rows);
        }
        self.glyphs.clear();
        self.chapter_switch_until = Some(Instant::now() + Duration::from_millis(700));
        self.pending_style_snapshot = None;
        self.style_undo.clear();
        self.style_redo.clear();
        self.launcher.message = Some(format!("{} ← {}", previous_metadata.title, metadata.title));
        true
    }

    fn try_continue_to_next_chapter(&mut self, key: KeyEvent) -> bool {
        if key.code != KeyCode::Down
            || !key.modifiers.is_empty()
            || !self.helix_is_normal_mode()
            || self.helix_is_modified()
            || self
                .chapter_switch_until
                .is_some_and(|until| Instant::now() < until)
        {
            return false;
        }

        let Some(current) = self.current_file.clone() else {
            return false;
        };
        let Some(metadata) = document::read_metadata(&current) else {
            return false;
        };
        if !metadata.kind.eq_ignore_ascii_case("chapter")
            || metadata.chapter.is_none()
            || metadata.project.trim().is_empty()
        {
            return false;
        }

        let Some(line) = self.helix_current_line() else {
            return false;
        };
        if let Some(editor) = self.editor.as_mut() {
            let _ = editor.flush_native();
        }
        let Ok(current_document) = document::read(&current) else {
            return false;
        };
        let total_lines = current_document
            .body
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1;
        if line < total_lines {
            return false;
        }

        let Ok(chapters) = document::project_chapters(&self.library.documents, &metadata.project)
        else {
            return false;
        };
        let Some(index) = chapters
            .iter()
            .position(|(path, _)| paths_equivalent(path, &current))
        else {
            return false;
        };
        let Some((next, next_metadata)) = chapters.get(index + 1) else {
            return false;
        };
        let Some(editor) = self.editor.as_mut() else {
            return false;
        };
        if editor.open_source(next).is_err() || editor.send_command(":goto 1").is_err() {
            return false;
        }

        self.current_file = Some(next.clone());
        self.track_tab(next.clone());
        self.source_modified = fs::metadata(next)
            .and_then(|metadata| metadata.modified())
            .ok();
        self.page_profile = next_metadata.page;
        self.word_count = document::read(next)
            .map(|document| document.body.split_whitespace().count())
            .unwrap_or(0);
        let (cols, rows) = self.terminal_size();
        self.parser.screen_mut().set_size(rows, cols);
        if let Some(editor) = self.editor.as_mut() {
            let _ = editor.resize(cols, rows);
        }
        self.glyphs.clear();
        self.chapter_switch_until = Some(Instant::now() + Duration::from_millis(700));
        self.pending_style_snapshot = None;
        self.style_undo.clear();
        self.style_redo.clear();
        self.launcher.message = Some(format!("{} → {}", metadata.title, next_metadata.title));
        true
    }

    fn helix_status_text(&self) -> String {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let start_row = rows.saturating_sub(3);
        let mut output = String::new();
        for row in start_row..rows {
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                output.push_str(cell.contents());
            }
            output.push('\n');
        }
        output
    }

    fn page_wrap_columns(&self) -> Option<usize> {
        // El reflow visual no debe reescribir el documento físico.
        None
    }

    fn helix_cursor_position(&self) -> Option<(usize, usize)> {
        status_position(&self.helix_status_text())
    }

    fn helix_current_line_prefix(&self) -> Option<String> {
        let (_, logical_column) = self.helix_cursor_position()?;
        let screen = self.parser.screen();
        let (row, screen_column) = screen.cursor_position();
        let before = logical_column.saturating_sub(1) as u16;
        let start = screen_column.saturating_sub(before);
        let mut prefix = String::new();
        for col in start..screen_column {
            let cell = screen.cell(row, col)?;
            if !cell.is_wide_continuation() {
                prefix.push_str(cell.contents());
            }
        }
        Some(prefix)
    }

    fn hard_wrap_typing_if_needed(&mut self, key: KeyEvent) -> bool {
        if !self.helix_is_insert_mode()
            || key.modifiers.contains(KeyModifiers::CONTROL)
            || key.modifiers.contains(KeyModifiers::ALT)
        {
            return false;
        }
        let KeyCode::Char(ch) = key.code else {
            return false;
        };
        let Some(limit) = self.page_wrap_columns() else {
            return false;
        };
        let Some((_, column)) = self.helix_cursor_position() else {
            return false;
        };
        if column <= limit {
            return false;
        }
        let Some(editor) = self.editor.as_ref() else {
            return false;
        };
        let win32 = editor.win32_input();

        if ch.is_whitespace() {
            let _ = editor.send_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), win32);
            return true;
        }

        let prefix = self.helix_current_line_prefix().unwrap_or_default();
        if prefix.chars().any(char::is_whitespace) {
            let _ = editor.send_key(KeyEvent::new(KeyCode::F(13), KeyModifiers::NONE), win32);
            let _ = editor.send_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), win32);
            let _ = editor.send_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), win32);
            let _ = editor.send_key(key, win32);
            return true;
        }
        false
    }

    fn helix_is_modified(&self) -> bool {
        self.helix_status_text().contains("[+]")
    }
    fn helix_current_line(&self) -> Option<usize> {
        status_line_number(&self.helix_status_text())
    }

    fn helix_is_insert_mode(&self) -> bool {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let start_row = rows.saturating_sub(3);
        for row in start_row..rows {
            let mut text = String::new();
            for col in 0..cols.min(32) {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                text.push_str(cell.contents());
            }
            if text.trim_start().starts_with("INSERTAR") {
                return true;
            }
        }
        false
    }

    fn helix_is_select_mode(&self) -> bool {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let start_row = rows.saturating_sub(3);
        for row in start_row..rows {
            let mut text = String::new();
            for col in 0..cols.min(32) {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                text.push_str(cell.contents());
            }
            if text.trim_start().starts_with("SELECCIÓN") {
                return true;
            }
        }
        false
    }

    fn helix_is_normal_mode(&self) -> bool {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let start_row = rows.saturating_sub(3);
        for row in start_row..rows {
            let mut text = String::new();
            for col in 0..cols.min(32) {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                text.push_str(cell.contents());
            }
            if text.trim_start().starts_with("NORMAL") {
                return true;
            }
        }
        false
    }

    fn import_selected(&mut self) -> bool {
        let Some(entry) = self.launcher.selected_entry().cloned() else {
            self.launcher.message =
                Some("Selecciona un TXT, Markdown o DOCX para importar.".into());
            return false;
        };
        if entry.directory || !document::is_importable_path(&entry.path) {
            self.launcher.message = Some("Formato importable: TXT, Markdown o DOCX.".into());
            return false;
        }
        match document::import_to_native(&entry.path, &self.library.documents) {
            Ok(target) => {
                self.launcher.message = Some(format!("Importado: {}", target.display()));
                self.launcher.cwd = self.library.documents.clone();
                self.launcher.refresh();
                if let Err(error) = self.open_editor(target) {
                    self.launcher.message = Some(error.to_string());
                    return false;
                }
                true
            }
            Err(error) => {
                self.launcher.message = Some(format!("No se pudo importar: {error}"));
                false
            }
        }
    }

    fn launcher_key(&mut self, key: KeyEvent) {
        if self.launcher.workspace_create_project {
            match key.code {
                KeyCode::Esc => {
                    self.launcher.workspace_create_project = false;
                    self.launcher.workspace_input.clear();
                }
                KeyCode::Enter => {
                    let name = self.launcher.workspace_input.trim().to_owned();
                    if name.is_empty() {
                        self.launcher.message = Some("Escribe el nombre de la obra.".into());
                    } else {
                        match world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &name,
                        ) {
                            Ok(_) => {
                                self.launcher.workspace_project = Some(name);
                                self.launcher.workspace_create_project = false;
                                self.launcher.workspace_project_picker = false;
                                self.launcher.workspace_input.clear();
                                self.launcher.workspace_selected = 0;
                                self.launcher.message = Some("Obra creada.".into());
                            }
                            Err(error) => {
                                self.launcher.message =
                                    Some(format!("No se pudo crear la obra: {error}"))
                            }
                        }
                    }
                }
                KeyCode::Backspace => {
                    self.launcher.workspace_input.pop();
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    self.launcher.workspace_input.push(ch)
                }
                _ => {}
            }
            self.render_launcher();
            return;
        }

        if self.launcher.workspace_project_picker {
            let projects = world::list_projects(&self.library.documents);
            match key.code {
                KeyCode::Esc => self.launcher.workspace_project_picker = false,
                KeyCode::Up => {
                    self.launcher.workspace_project_picker_row =
                        self.launcher.workspace_project_picker_row.saturating_sub(1)
                }
                KeyCode::Down => {
                    self.launcher.workspace_project_picker_row =
                        (self.launcher.workspace_project_picker_row + 1)
                            .min(projects.len().saturating_sub(1))
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.launcher.workspace_project_picker = false;
                    self.launcher.workspace_create_project = true;
                    self.launcher.workspace_input.clear();
                }
                KeyCode::Enter => {
                    if let Some(project) = projects
                        .get(self.launcher.workspace_project_picker_row)
                        .cloned()
                    {
                        self.launcher.workspace_project = Some(project);
                        self.launcher.workspace_project_picker = false;
                        self.launcher.workspace_selected = 0;
                        self.launcher.workspace_detail = false;
                        self.launcher.workspace_row = 0;
                    }
                }
                _ => {}
            }
            self.render_launcher();
            return;
        }

        if let Some(project) = self.launcher.workspace_project.clone() {
            let section = WorldSection::ALL[self
                .launcher
                .workspace_selected
                .min(WorldSection::ALL.len() - 1)];

            if self.launcher.workspace_delete_confirm {
                match key.code {
                    KeyCode::Esc => self.launcher.workspace_delete_confirm = false,
                    KeyCode::Enter => {
                        match world::delete_project(&self.library.documents, &project) {
                            Ok(count) => {
                                self.launcher.workspace_project = None;
                                self.launcher.workspace_delete_confirm = false;
                                self.launcher.refresh();
                                self.launcher.message = Some(format!(
                                    "Obra eliminada · {count} archivo(s) retirado(s)."
                                ));
                            }
                            Err(error) => {
                                self.launcher.message =
                                    Some(format!("No se pudo eliminar la obra: {error}"))
                            }
                        }
                    }
                    _ => {}
                }
                self.render_launcher();
                return;
            }

            if self.launcher.workspace_visual {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('v') | KeyCode::Char('V') => {
                        self.launcher.workspace_visual = false
                    }
                    KeyCode::Char('+') | KeyCode::Char('=') => {
                        self.launcher.workspace_visual_zoom =
                            (self.launcher.workspace_visual_zoom - 1).max(1)
                    }
                    KeyCode::Char('-') => {
                        self.launcher.workspace_visual_zoom =
                            (self.launcher.workspace_visual_zoom + 1).min(8)
                    }
                    KeyCode::Left
                        if key.modifiers.contains(KeyModifiers::SHIFT)
                            && section == WorldSection::Characters =>
                    {
                        if let Ok(mut workspace) = world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        ) {
                            let _ = workspace.move_character(self.launcher.workspace_row, -2, 0);
                        }
                    }
                    KeyCode::Right
                        if key.modifiers.contains(KeyModifiers::SHIFT)
                            && section == WorldSection::Characters =>
                    {
                        if let Ok(mut workspace) = world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        ) {
                            let _ = workspace.move_character(self.launcher.workspace_row, 2, 0);
                        }
                    }
                    KeyCode::Up
                        if key.modifiers.contains(KeyModifiers::SHIFT)
                            && section == WorldSection::Characters =>
                    {
                        if let Ok(mut workspace) = world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        ) {
                            let _ = workspace.move_character(self.launcher.workspace_row, 0, -1);
                        }
                    }
                    KeyCode::Down
                        if key.modifiers.contains(KeyModifiers::SHIFT)
                            && section == WorldSection::Characters =>
                    {
                        if let Ok(mut workspace) = world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        ) {
                            let _ = workspace.move_character(self.launcher.workspace_row, 0, 1);
                        }
                    }
                    KeyCode::Char('h') | KeyCode::Char('H')
                        if section == WorldSection::Characters =>
                    {
                        if let Ok(mut workspace) = world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        ) {
                            match workspace.toggle_character_visibility(self.launcher.workspace_row)
                            {
                                Ok(visible) => {
                                    self.launcher.message = Some(if visible {
                                        "Ficha visible.".into()
                                    } else {
                                        "Ficha oculta.".into()
                                    })
                                }
                                Err(error) => {
                                    self.launcher.message =
                                        Some(format!("No se pudo cambiar visibilidad: {error}"))
                                }
                            }
                        }
                    }
                    KeyCode::Char('f') | KeyCode::Char('F')
                        if section == WorldSection::Characters =>
                    {
                        self.launcher.workspace_visual_focus =
                            !self.launcher.workspace_visual_focus;
                    }
                    KeyCode::Char('[') if section == WorldSection::Maps => {
                        self.launcher.workspace_marker_type =
                            self.launcher.workspace_marker_type.saturating_sub(1)
                    }
                    KeyCode::Char(']') if section == WorldSection::Maps => {
                        self.launcher.workspace_marker_type =
                            (self.launcher.workspace_marker_type + 1).min(5)
                    }
                    KeyCode::Char('m') | KeyCode::Char('M') if section == WorldSection::Maps => {
                        if let Ok(mut workspace) = world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        ) {
                            let types =
                                ["Capital", "Ciudad", "Ruina", "Puerto", "Fortaleza", "Lugar"];
                            let marker_type =
                                types[self.launcher.workspace_marker_type.min(types.len() - 1)];
                            let count = workspace
                                .record_fields(WorldSection::Maps, self.launcher.workspace_row)
                                .len();
                            let _ = workspace.add_map_marker(
                                self.launcher.workspace_row,
                                &format!("{marker_type} {}", count + 1),
                                marker_type,
                                self.launcher.workspace_visual_x,
                                self.launcher.workspace_visual_y,
                            );
                            self.launcher.message =
                                Some(format!("Marcador {marker_type} añadido."));
                        }
                    }
                    KeyCode::Left => self.launcher.workspace_visual_x -= 2,
                    KeyCode::Right => self.launcher.workspace_visual_x += 2,
                    KeyCode::Up => self.launcher.workspace_visual_y -= 1,
                    KeyCode::Down => self.launcher.workspace_visual_y += 1,
                    _ => {}
                }
                self.render_launcher();
                return;
            }

            if let Some(field) = self.launcher.workspace_edit_field.clone() {
                match key.code {
                    KeyCode::Esc => {
                        self.launcher.workspace_edit_field = None;
                        self.launcher.workspace_input.clear();
                    }
                    KeyCode::Enter => {
                        let value = self.launcher.workspace_input.clone();
                        let record = self
                            .launcher
                            .workspace_edit_index
                            .unwrap_or(self.launcher.workspace_row);
                        match world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        )
                        .and_then(|mut workspace| {
                            workspace.set_field(section, record, &field, &value)
                        }) {
                            Ok(true) => {
                                self.launcher.message = Some(format!("{} actualizado", field))
                            }
                            Ok(false) => self.launcher.message = Some("Campo no editable.".into()),
                            Err(error) => {
                                self.launcher.message =
                                    Some(format!("No se pudo guardar WBW: {error}"))
                            }
                        }
                        self.launcher.workspace_edit_field = None;
                        self.launcher.workspace_input.clear();
                    }
                    KeyCode::Backspace => {
                        self.launcher.workspace_input.pop();
                    }
                    KeyCode::Char(ch)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        self.launcher.workspace_input.push(ch);
                    }
                    _ => {}
                }
                self.render_launcher();
                return;
            }

            if self.launcher.workspace_new {
                match key.code {
                    KeyCode::Esc => {
                        self.launcher.workspace_new = false;
                        self.launcher.workspace_input.clear();
                    }
                    KeyCode::Enter => {
                        let title = self.launcher.workspace_input.trim().to_owned();
                        if !title.is_empty() {
                            let result = world::ProjectWorkspace::load_or_create(
                                &self.library.documents,
                                &project,
                            )
                            .and_then(|mut workspace| {
                                if section == WorldSection::Manuscript {
                                    workspace.create_chapter(&title).map(|_| ())
                                } else {
                                    workspace.add_record(section, &title)
                                }
                            });
                            match result {
                                Ok(()) => {
                                    self.launcher.message =
                                        Some(format!("{} añadido a {}", title, section.label()))
                                }
                                Err(error) => {
                                    self.launcher.message =
                                        Some(format!("No se pudo guardar WBW: {error}"))
                                }
                            }
                        }
                        self.launcher.workspace_new = false;
                        self.launcher.workspace_input.clear();
                    }
                    KeyCode::Backspace => {
                        self.launcher.workspace_input.pop();
                    }
                    KeyCode::Char(ch)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        self.launcher.workspace_input.push(ch);
                    }
                    _ => {}
                }
                self.render_launcher();
                return;
            }

            if self.launcher.workspace_record_open {
                if let Ok(workspace) =
                    world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                {
                    let record = self
                        .launcher
                        .workspace_edit_index
                        .unwrap_or(self.launcher.workspace_row);
                    let fields = workspace.record_fields(section, record);
                    match key.code {
                        KeyCode::Esc => {
                            self.launcher.workspace_record_open = false;
                            self.launcher.workspace_field = 0;
                            self.launcher.workspace_edit_index = None;
                        }
                        KeyCode::Up => {
                            self.launcher.workspace_field =
                                self.launcher.workspace_field.saturating_sub(1)
                        }
                        KeyCode::Down => {
                            self.launcher.workspace_field = (self.launcher.workspace_field + 1)
                                .min(fields.len().saturating_sub(1))
                        }
                        KeyCode::Enter | KeyCode::Char('e') | KeyCode::Char('E') => {
                            if let Some(row) = fields.get(self.launcher.workspace_field) {
                                self.launcher.workspace_edit_field = Some(row.label.clone());
                                self.launcher.workspace_input = row.detail.clone();
                            }
                        }
                        _ => {}
                    }
                }
                self.render_launcher();
                return;
            }

            match key.code {
                KeyCode::Esc => {
                    if self.launcher.workspace_detail {
                        self.launcher.workspace_detail = false;
                        self.launcher.workspace_row = 0;
                    } else {
                        self.launcher.workspace_project = None;
                        self.launcher.workspace_selected = 0;
                    }
                }
                KeyCode::Up
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && self.launcher.workspace_detail
                        && (section.is_record_list() || section == WorldSection::Manuscript) =>
                {
                    if let Ok(mut workspace) =
                        world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                    {
                        let result = if section == WorldSection::Manuscript {
                            workspace.move_manuscript(self.launcher.workspace_row, -1)
                        } else {
                            workspace.move_record(section, self.launcher.workspace_row, -1)
                        };
                        if let Ok(index) = result {
                            self.launcher.workspace_row = index;
                        }
                    }
                }
                KeyCode::Down
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && self.launcher.workspace_detail
                        && (section.is_record_list() || section == WorldSection::Manuscript) =>
                {
                    if let Ok(mut workspace) =
                        world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                    {
                        let result = if section == WorldSection::Manuscript {
                            workspace.move_manuscript(self.launcher.workspace_row, 1)
                        } else {
                            workspace.move_record(section, self.launcher.workspace_row, 1)
                        };
                        if let Ok(index) = result {
                            self.launcher.workspace_row = index;
                        }
                    }
                }
                KeyCode::Up => {
                    if self.launcher.workspace_detail {
                        self.launcher.workspace_row = self.launcher.workspace_row.saturating_sub(1);
                    } else {
                        self.launcher.workspace_selected =
                            self.launcher.workspace_selected.saturating_sub(1);
                    }
                }
                KeyCode::Down => {
                    if self.launcher.workspace_detail {
                        if let Ok(workspace) = world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        ) {
                            let max = workspace.rows(section).len().saturating_sub(1);
                            self.launcher.workspace_row =
                                (self.launcher.workspace_row + 1).min(max);
                        }
                    } else {
                        self.launcher.workspace_selected =
                            (self.launcher.workspace_selected + 1).min(WorldSection::ALL.len() - 1);
                    }
                }
                KeyCode::Char('n') | KeyCode::Char('N')
                    if self.launcher.workspace_detail
                        && (section.is_record_list() || section == WorldSection::Manuscript) =>
                {
                    self.launcher.workspace_new = true;
                    self.launcher.workspace_input.clear();
                    self.launcher.message = None;
                }
                KeyCode::Char('d') | KeyCode::Char('D')
                    if self.launcher.workspace_detail
                        && (section.is_record_list() || section == WorldSection::Manuscript) =>
                {
                    if let Ok(mut workspace) =
                        world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                    {
                        let result = if section == WorldSection::Manuscript {
                            workspace.delete_manuscript(self.launcher.workspace_row)
                        } else {
                            workspace.delete_record(section, self.launcher.workspace_row)
                        };
                        match result {
                            Ok(true) => {
                                self.launcher.message = Some("Registro eliminado.".into());
                                self.launcher.workspace_row =
                                    self.launcher.workspace_row.saturating_sub(1);
                            }
                            Ok(false) => {}
                            Err(error) => {
                                self.launcher.message =
                                    Some(format!("No se pudo eliminar: {error}"))
                            }
                        }
                    }
                }
                KeyCode::Char('r') | KeyCode::Char('R')
                    if self.launcher.workspace_detail && section.is_record_list() =>
                {
                    if let Ok(workspace) =
                        world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                        && let Some(row) = workspace.rows(section).get(self.launcher.workspace_row)
                    {
                        self.launcher.workspace_edit_index = Some(self.launcher.workspace_row);
                        let fields = workspace.record_fields(section, self.launcher.workspace_row);
                        let title_field = fields
                            .iter()
                            .find(|field| field.label == "title")
                            .or_else(|| fields.iter().find(|field| field.label == "name"));
                        if let Some(field) = title_field {
                            self.launcher.workspace_edit_field = Some(field.label.clone());
                            self.launcher.workspace_input = row.label.clone();
                        }
                    }
                }
                KeyCode::Char('a') | KeyCode::Char('A')
                    if self.launcher.workspace_detail && section == WorldSection::Media =>
                {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter(
                            "Multimedia",
                            &[
                                "mp3", "mp4", "ogg", "vob", "wav", "flac", "m4a", "webm", "mov",
                                "avi", "mkv",
                            ],
                        )
                        .pick_file()
                    {
                        let title = path
                            .file_stem()
                            .and_then(|v| v.to_str())
                            .unwrap_or("Medio")
                            .to_owned();
                        match world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        )
                        .and_then(|mut workspace| workspace.add_media(&title, &path))
                        {
                            Ok(()) => {
                                self.launcher.message = Some(format!("Medio añadido: {title}"))
                            }
                            Err(error) => {
                                self.launcher.message =
                                    Some(format!("No se pudo añadir medio: {error}"))
                            }
                        }
                    }
                }
                KeyCode::Char('b') | KeyCode::Char('B') if !self.launcher.workspace_detail => {
                    match world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                        .and_then(|workspace| {
                            workspace.export_package(&self.library.documents, &self.library.exports)
                        }) {
                        Ok(path) => {
                            self.launcher.message = Some(format!("Paquete WBW: {}", path.display()))
                        }
                        Err(error) => {
                            self.launcher.message =
                                Some(format!("No se pudo exportar WBW: {error}"))
                        }
                    }
                }
                KeyCode::Char('i') | KeyCode::Char('I') if !self.launcher.workspace_detail => {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Worldbuilder Writer", &["wbw"])
                        .pick_file()
                    {
                        match wbw_tools::validate_package(&path).and_then(|_| {
                            world::ProjectWorkspace::import_package(&path, &self.library.documents)
                        }) {
                            Ok(workspace) => {
                                self.launcher.workspace_project = Some(workspace.name);
                                self.launcher.message =
                                    Some("Paquete WBW validado e importado.".into());
                            }
                            Err(error) => {
                                self.launcher.message =
                                    Some(format!("No se pudo importar WBW: {error}"))
                            }
                        }
                    }
                }
                KeyCode::Char('p') | KeyCode::Char('P') => {
                    match world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                        .and_then(|workspace| {
                            wbw_tools::export_dossier_pdf(
                                &workspace,
                                &self.library.exports,
                                if self.launcher.workspace_detail {
                                    Some(section)
                                } else {
                                    None
                                },
                            )
                        }) {
                        Ok(path) => {
                            self.launcher.message = Some(format!("PDF WBW: {}", path.display()))
                        }
                        Err(error) => {
                            self.launcher.message =
                                Some(format!("No se pudo exportar PDF: {error}"))
                        }
                    }
                }
                KeyCode::Char('k') | KeyCode::Char('K') if !self.launcher.workspace_detail => {
                    if let Some(directory) = rfd::FileDialog::new().pick_folder() {
                        match world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        )
                        .and_then(|workspace| {
                            wbw_tools::backup_to_directory(
                                &workspace,
                                &self.library.documents,
                                &directory,
                            )
                        }) {
                            Ok(path) => {
                                self.launcher.message =
                                    Some(format!("Copia WBW: {}", path.display()))
                            }
                            Err(error) => {
                                self.launcher.message =
                                    Some(format!("No se pudo crear copia: {error}"))
                            }
                        }
                    }
                }
                KeyCode::Char('x') | KeyCode::Char('X') if !self.launcher.workspace_detail => {
                    self.launcher.workspace_delete_confirm = true;
                }
                KeyCode::Char('v') | KeyCode::Char('V')
                    if self.launcher.workspace_detail
                        && matches!(
                            section,
                            WorldSection::Characters
                                | WorldSection::Relationships
                                | WorldSection::Maps
                                | WorldSection::Timeline
                                | WorldSection::Layout
                        ) =>
                {
                    self.launcher.workspace_visual = true;
                    self.launcher.workspace_visual_zoom = 1;
                    self.launcher.workspace_visual_x = 0;
                    self.launcher.workspace_visual_y = 0;
                }
                KeyCode::Char('1'..='6')
                    if self.launcher.workspace_detail && section == WorldSection::Layout =>
                {
                    let preset = match key.code {
                        KeyCode::Char(ch) => ch.to_digit(10).unwrap_or(1) as usize,
                        _ => 1,
                    };
                    if let Ok(mut workspace) =
                        world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                    {
                        match wbw_tools::apply_layout_preset(&mut workspace, preset) {
                            Ok(()) => {
                                self.launcher.message =
                                    Some(format!("Preset de maquetación {preset} aplicado."))
                            }
                            Err(error) => {
                                self.launcher.message =
                                    Some(format!("No se pudo aplicar preset: {error}"))
                            }
                        }
                    }
                }
                KeyCode::Char('1'..='4')
                    if self.launcher.workspace_detail && section == WorldSection::Settings =>
                {
                    let preset = match key.code {
                        KeyCode::Char(ch) => ch.to_digit(10).unwrap_or(1) as usize,
                        _ => 1,
                    };
                    if let Ok(mut workspace) =
                        world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                    {
                        match wbw_tools::apply_theme_preset(&mut workspace, preset) {
                            Ok(()) => {
                                self.launcher.message = Some(format!("Tema {preset} aplicado."))
                            }
                            Err(error) => {
                                self.launcher.message =
                                    Some(format!("No se pudo aplicar tema: {error}"))
                            }
                        }
                    }
                }
                KeyCode::Char('a') | KeyCode::Char('A')
                    if self.launcher.workspace_detail
                        && matches!(section, WorldSection::Project | WorldSection::Maps) =>
                {
                    if let Some(path) = rfd::FileDialog::new().pick_file()
                        && let Ok(mut workspace) = world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        )
                    {
                        if section == WorldSection::Maps {
                            let _ = workspace.set_field(
                                section,
                                self.launcher.workspace_row,
                                "background",
                                &path.to_string_lossy(),
                            );
                            self.launcher.message =
                                Some("Imagen de fondo del mapa asignada.".into());
                        } else {
                            let rows = workspace.rows(section);
                            let key_name = rows
                                .get(self.launcher.workspace_row)
                                .map(|row| row.label.as_str())
                                .filter(|name| matches!(*name, "cover" | "banner" | "icon"))
                                .unwrap_or("cover")
                                .to_owned();
                            let _ =
                                workspace.set_field(section, 0, &key_name, &path.to_string_lossy());
                            self.launcher.message = Some(format!("{} asignado.", key_name));
                        }
                    }
                }
                KeyCode::Char('c') | KeyCode::Char('C')
                    if self.launcher.workspace_detail && section == WorldSection::Scenes =>
                {
                    self.launcher.workspace_scene_compact = !self.launcher.workspace_scene_compact;
                }
                KeyCode::Char('f') | KeyCode::Char('F')
                    if self.launcher.workspace_detail
                        && matches!(section, WorldSection::Manuscript | WorldSection::Scenes) =>
                {
                    if let Ok(workspace) =
                        world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                        && self.launcher.workspace_row < workspace.rows(section).len()
                    {
                        self.launcher.workspace_record_open = true;
                        self.launcher.workspace_edit_index = Some(self.launcher.workspace_row);
                        self.launcher.workspace_field = 0;
                    }
                }
                KeyCode::Char('s') | KeyCode::Char('S')
                    if self.launcher.workspace_detail
                        && matches!(section, WorldSection::Manuscript | WorldSection::Scenes) =>
                {
                    if let Ok(mut workspace) =
                        world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                    {
                        match workspace.cycle_writing_status(
                            section,
                            self.launcher.workspace_row,
                        ) {
                            Ok(Some(status)) => {
                                self.launcher.message = Some(format!(
                                    "Estado: {}",
                                    world::writing_status_label(&status)
                                ));
                            }
                            Ok(None) => {}
                            Err(error) => {
                                self.launcher.message =
                                    Some(format!("No se pudo cambiar el estado: {error}"));
                            }
                        }
                    }
                }
                KeyCode::Char('i') | KeyCode::Char('I')
                    if self.launcher.workspace_detail && section == WorldSection::Manuscript =>
                {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Manuscrito", &["txt", "text", "md", "markdown", "docx"])
                        .pick_file()
                    {
                        match world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        )
                        .and_then(|mut workspace| workspace.import_chapter(&path))
                        {
                            Ok(target) => {
                                self.launcher.message =
                                    Some(format!("Capítulo importado: {}", target.display()))
                            }
                            Err(error) => {
                                self.launcher.message =
                                    Some(format!("No se pudo importar capítulo: {error}"))
                            }
                        }
                    }
                }
                KeyCode::Char('i') | KeyCode::Char('I')
                    if self.launcher.workspace_detail && section == WorldSection::References =>
                {
                    if let Some(path) = rfd::FileDialog::new().pick_file() {
                        let title = path
                            .file_stem()
                            .and_then(|value| value.to_str())
                            .unwrap_or("Referencia")
                            .to_owned();
                        if let Ok(mut workspace) = world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        ) {
                            let index = workspace.rows(WorldSection::References).len();
                            if let Err(error) = workspace
                                .add_record(WorldSection::References, &title)
                                .and_then(|_| {
                                    workspace
                                        .set_field(
                                            WorldSection::References,
                                            index,
                                            "target",
                                            &path.to_string_lossy(),
                                        )
                                        .map(|_| ())
                                })
                                .and_then(|_| {
                                    workspace
                                        .set_field(
                                            WorldSection::References,
                                            index,
                                            "source_name",
                                            path.file_name()
                                                .and_then(|value| value.to_str())
                                                .unwrap_or("Referencia"),
                                        )
                                        .map(|_| ())
                                })
                            {
                                self.launcher.message =
                                    Some(format!("No se pudo importar referencia: {error}"));
                            } else {
                                self.launcher.message =
                                    Some(format!("Referencia importada: {title}"));
                            }
                        }
                    }
                }
                KeyCode::Char('t') | KeyCode::Char('T') if section == WorldSection::Review => {
                    match world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                        .and_then(|mut workspace| wbw_tools::review_project(&mut workspace))
                    {
                        Ok(count) => {
                            self.launcher.message =
                                Some(format!("Revisión terminada · {count} hallazgo(s)."))
                        }
                        Err(error) => {
                            self.launcher.message = Some(format!("No se pudo revisar: {error}"))
                        }
                    }
                }
                KeyCode::Char('o') | KeyCode::Char('O')
                    if self.launcher.workspace_detail
                        && matches!(section, WorldSection::Media | WorldSection::References) =>
                {
                    if let Ok(workspace) =
                        world::ProjectWorkspace::load_or_create(&self.library.documents, &project)
                    {
                        let target = if section == WorldSection::Media {
                            wbw_tools::media_target(&workspace, self.launcher.workspace_row)
                        } else {
                            wbw_tools::reference_target(&workspace, self.launcher.workspace_row)
                        };
                        if let Some(target) = target {
                            match wbw_tools::open_external(&target) {
                                Ok(()) => {
                                    self.launcher.message = Some(format!("Abierto: {target}"))
                                }
                                Err(error) => {
                                    self.launcher.message =
                                        Some(format!("No se pudo abrir: {error}"))
                                }
                            }
                        } else {
                            self.launcher.message = Some("El registro no tiene ruta o URL.".into());
                        }
                    }
                }
                KeyCode::Enter => {
                    if self.launcher.workspace_detail {
                        if let Ok(workspace) = world::ProjectWorkspace::load_or_create(
                            &self.library.documents,
                            &project,
                        ) {
                            let rows = workspace.rows(section);
                            if let Some(path) = rows
                                .get(self.launcher.workspace_row)
                                .and_then(|row| row.path.clone())
                                .filter(|path| path.is_file())
                            {
                                self.launcher.workspace_project = None;
                                self.launcher.workspace_detail = false;
                                self.launcher.workspace_row = 0;
                                let result = if self.editor.is_some() {
                                    self.open_in_tab(path)
                                } else {
                                    self.open_editor(path)
                                };
                                if let Err(error) = result {
                                    self.launcher.message = Some(error.to_string());
                                }
                                return;
                            }
                            if section.is_record_list() && self.launcher.workspace_row < rows.len()
                            {
                                self.launcher.workspace_record_open = true;
                                self.launcher.workspace_edit_index =
                                    Some(self.launcher.workspace_row);
                                self.launcher.workspace_field = 0;
                            } else if matches!(
                                section,
                                WorldSection::Project
                                    | WorldSection::Layout
                                    | WorldSection::Settings
                            ) && let Some(row) = rows.get(self.launcher.workspace_row)
                            {
                                self.launcher.workspace_edit_field = Some(row.label.clone());
                                self.launcher.workspace_input = row.detail.clone();
                            }
                        }
                    } else {
                        self.launcher.workspace_detail = true;
                        self.launcher.workspace_row = 0;
                    }
                }
                _ => {}
            }
            if self.editor.is_none() {
                self.render_launcher();
            }
            return;
        }

        if let Some(path) = self.launcher.project_editing.clone() {
            match key.code {
                KeyCode::Esc => {
                    self.launcher.project_editing = None;
                    self.launcher.project_name.clear();
                    self.launcher.project_chapter.clear();
                    self.launcher.project_stage = 0;
                }
                KeyCode::Enter if self.launcher.project_stage == 0 => {
                    self.launcher.project_stage = 1;
                }
                KeyCode::Enter => {
                    let chapter = self.launcher.project_chapter.trim().parse::<u32>().ok();
                    match document::set_project_assignment(
                        &path,
                        &self.launcher.project_name,
                        chapter,
                    ) {
                        Ok(()) => {
                            self.launcher.message = Some(if let Some(chapter) = chapter {
                                format!(
                                    "Proyecto: {} · capítulo {chapter}",
                                    self.launcher.project_name.trim()
                                )
                            } else {
                                format!("Proyecto: {}", self.launcher.project_name.trim())
                            });
                            self.launcher.project_editing = None;
                            self.launcher.project_name.clear();
                            self.launcher.project_chapter.clear();
                            self.launcher.project_stage = 0;
                            self.launcher.refresh();
                        }
                        Err(error) => {
                            self.launcher.message =
                                Some(format!("No se pudo guardar proyecto: {error}"))
                        }
                    }
                }
                KeyCode::Backspace => {
                    if self.launcher.project_stage == 0 {
                        self.launcher.project_name.pop();
                    } else {
                        self.launcher.project_chapter.pop();
                    }
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    if self.launcher.project_stage == 0 {
                        self.launcher.project_name.push(ch);
                    } else if ch.is_ascii_digit() {
                        self.launcher.project_chapter.push(ch);
                    }
                }
                _ => {}
            }
            self.render_launcher();
            return;
        }

        if let Some(source) = self.launcher.exporting.clone() {
            match key.code {
                KeyCode::Esc => {
                    self.launcher.exporting = None;
                    self.launcher.export_selected = 0;
                    self.launcher.message = None;
                }
                KeyCode::Up => {
                    self.launcher.export_selected = self.launcher.export_selected.saturating_sub(1)
                }
                KeyCode::Down => {
                    self.launcher.export_selected = (self.launcher.export_selected + 1).min(5)
                }
                KeyCode::Enter => {
                    let export_format = ExportFormat::ALL[self.launcher.export_selected % 3];
                    let scope = if self.launcher.export_selected < 3 {
                        ExportScope::Document
                    } else {
                        ExportScope::Project
                    };
                    match export::export(
                        &source,
                        &self.library.documents,
                        &self.library.exports,
                        export_format,
                        scope,
                    ) {
                        Ok(target) => {
                            self.launcher.message =
                                Some(format!("Exportado: {}", target.display()));
                            self.launcher.exporting = None;
                            self.launcher.export_selected = 0;
                        }
                        Err(error) => {
                            self.launcher.message = Some(format!("No se pudo exportar: {error}"))
                        }
                    }
                }
                _ => {}
            }
            self.render_launcher();
            return;
        }

        if self.launcher.creating_folder {
            match key.code {
                KeyCode::Esc => {
                    self.launcher.creating_folder = false;
                    self.launcher.new_name.clear();
                    self.launcher.message = None;
                }
                KeyCode::Enter => {
                    let name = self.launcher.new_name.trim().to_owned();
                    if name.is_empty() {
                        self.launcher.message = Some("Escribe un nombre de carpeta.".into());
                    } else if name.contains('/') || name.contains('\\') {
                        self.launcher.message =
                            Some("El nombre de la carpeta no puede contener / ni \\.".into());
                    } else {
                        let path = self.launcher.cwd.join(&name);
                        if path.exists() {
                            self.launcher.message =
                                Some("Ya existe un archivo o carpeta con ese nombre.".into());
                        } else {
                            match fs::create_dir(&path) {
                                Ok(()) => {
                                    self.launcher.creating_folder = false;
                                    self.launcher.new_name.clear();
                                    self.launcher.message = Some(format!("Carpeta creada: {name}"));
                                    self.launcher.refresh();
                                }
                                Err(error) => {
                                    self.launcher.message =
                                        Some(format!("No se pudo crear la carpeta: {error}"))
                                }
                            }
                        }
                    }
                }
                KeyCode::Backspace => {
                    self.launcher.new_name.pop();
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !matches!(ch, '\r' | '\n') =>
                {
                    self.launcher.new_name.push(ch)
                }
                _ => {}
            }
            self.render_launcher();
            return;
        }

        if self.launcher.creating {
            match key.code {
                KeyCode::Esc => {
                    self.launcher.creating = false;
                    self.launcher.new_name.clear();
                    self.launcher.message = None;
                }
                KeyCode::Enter => {
                    let name = self.launcher.new_name.trim().to_owned();
                    if name.is_empty() {
                        self.launcher.message = Some("Escribe un nombre de archivo.".into());
                    } else {
                        let path = document::default_path_for_name(&self.launcher.cwd, &name);
                        if path.is_dir() {
                            self.launcher.message =
                                Some("Ese nombre corresponde a un directorio.".into());
                        } else if path.exists() {
                            self.launcher.message = Some("Ese documento ya existe.".into());
                        } else {
                            let title = path
                                .file_stem()
                                .and_then(|value| value.to_str())
                                .unwrap_or("Documento")
                                .to_owned();
                            let create_result = if document::is_native_path(&path) {
                                document::create_native(&path, &title)
                            } else {
                                document::create_plain_text(&path)
                            };
                            match create_result {
                                Ok(()) => {
                                    self.launcher.creating = false;
                                    self.launcher.new_name.clear();
                                    self.launcher.message = None;
                                    self.launcher.refresh();
                                    if let Err(error) = self.open_editor(path) {
                                        self.launcher.message = Some(error.to_string());
                                    }
                                }
                                Err(error) => {
                                    self.launcher.message =
                                        Some(format!("No se pudo crear el documento: {error}"))
                                }
                            }
                        }
                    }
                }
                KeyCode::Backspace => {
                    self.launcher.new_name.pop();
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !matches!(ch, '\r' | '\n') =>
                {
                    self.launcher.new_name.push(ch)
                }
                _ => {}
            }
            self.render_launcher();
            return;
        }

        match key.code {
            KeyCode::Up => self.launcher.selected = self.launcher.selected.saturating_sub(1),
            KeyCode::Down => {
                self.launcher.selected =
                    (self.launcher.selected + 1).min(self.launcher.entries.len() + 2)
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                self.launcher.selected = 2;
                self.launcher.creating = true;
                self.launcher.new_name.clear();
                self.launcher.message = None;
            }
            KeyCode::Char('f') | KeyCode::Char('F') => {
                self.launcher.creating_folder = true;
                self.launcher.new_name.clear();
                self.launcher.message = None;
            }
            KeyCode::Char('r') | KeyCode::Char('R') => self.launcher.refresh(),
            KeyCode::Char('i') | KeyCode::Char('I') => {
                if self.import_selected() {
                    return;
                }
            }

            KeyCode::Char('p') | KeyCode::Char('P') => {
                if let Some(entry) = self.launcher.selected_entry().cloned()
                    && !entry.directory
                    && document::is_native_path(&entry.path)
                {
                    let metadata = entry.metadata.unwrap_or_else(|| DocumentMetadata {
                        title: entry.name.clone(),
                        ..DocumentMetadata::default()
                    });
                    self.launcher.project_name = metadata.project;
                    self.launcher.project_chapter = metadata
                        .chapter
                        .map(|value| value.to_string())
                        .unwrap_or_default();
                    self.launcher.project_stage = 0;
                    self.launcher.project_editing = Some(entry.path);
                    self.launcher.message = None;
                } else {
                    self.launcher.message =
                        Some("Selecciona un documento TXT o HSST para asignar proyecto.".into());
                }
            }
            KeyCode::Char('e') | KeyCode::Char('E') => {
                if let Some(entry) = self.launcher.selected_entry().cloned()
                    && !entry.directory
                {
                    self.launcher.exporting = Some(entry.path);
                    self.launcher.export_selected = 0;
                    self.launcher.message = None;
                }
            }
            KeyCode::Char('w') | KeyCode::Char('W') => {
                let selected_project = self
                    .launcher
                    .selected_entry()
                    .and_then(|entry| entry.metadata.as_ref())
                    .map(|metadata| metadata.project.trim().to_owned())
                    .filter(|project| !project.is_empty());
                if let Some(project) = selected_project {
                    self.launcher.workspace_project = Some(project);
                    self.launcher.workspace_selected = 0;
                    self.launcher.workspace_detail = false;
                    self.launcher.workspace_row = 0;
                    self.launcher.message = None;
                } else {
                    self.launcher.workspace_project_picker = true;
                    self.launcher.workspace_project_picker_row = 0;
                    if world::list_projects(&self.library.documents).is_empty() {
                        self.launcher.workspace_project_picker = false;
                        self.launcher.workspace_create_project = true;
                        self.launcher.workspace_input.clear();
                    }
                }
            }
            KeyCode::Char('j') | KeyCode::Char('J') => {
                self.launcher.workspace_create_project = true;
                self.launcher.workspace_input.clear();
                self.launcher.message = None;
            }
            KeyCode::F(11) => {
                self.zen_requested = !self.zen_requested;
                self.launcher.message = Some(if self.zen_requested {
                    "Pantalla completa seleccionada.".into()
                } else {
                    "Modo ventana seleccionado.".into()
                });
            }
            KeyCode::Char('z') | KeyCode::Char('Z') => {
                self.zen_requested = !self.zen_requested;
                self.launcher.message = Some(if self.zen_requested {
                    "Zenmode real seleccionado.".into()
                } else {
                    "Modo normal seleccionado.".into()
                });
            }
            KeyCode::Backspace => {
                if let Some(parent) = self.launcher.cwd.parent().map(Path::to_path_buf) {
                    self.launcher.cwd = parent;
                    self.launcher.selected = 0;
                    self.launcher.message = None;
                    self.launcher.refresh();
                }
            }
            KeyCode::Esc => {
                let _ = slint::quit_event_loop();
            }
            KeyCode::Enter => match self.launcher.selected {
                0 => {
                    self.zen_requested = false;
                    self.launcher.message = Some("Modo normal seleccionado.".into());
                }
                1 => {
                    self.zen_requested = true;
                    self.launcher.message = Some("Zenmode real seleccionado.".into());
                }
                2 => {
                    self.launcher.creating = true;
                    self.launcher.new_name.clear();
                    self.launcher.message = None;
                }
                _ => {
                    if let Some(entry) = self.launcher.selected_entry().cloned() {
                        if entry.directory {
                            self.launcher.cwd = entry.path;
                            self.launcher.selected = 0;
                            self.launcher.message = None;
                            self.launcher.refresh();
                        } else if entry
                            .path
                            .extension()
                            .and_then(|value| value.to_str())
                            .is_some_and(|value| value.eq_ignore_ascii_case("docx"))
                        {
                            let _ = self.import_selected();
                        } else if let Err(error) = self.open_editor(entry.path) {
                            self.launcher.message = Some(error.to_string());
                        }
                    }
                }
            },
            _ => {}
        }

        if self.editor.is_none() {
            self.render_launcher();
        }
    }

    fn render_launcher(&mut self) {
        let (cols, rows) = self.terminal_size();
        let width = cols as usize;
        let frame_width = width.saturating_sub(4).clamp(44, 96);
        let inner_width = frame_width.saturating_sub(2);
        let mut out = String::from("\x1b[2J\x1b[H\x1b[?25l");

        push_line(
            &mut out,
            &format!("\x1b[38;5;244m╭{}╮\x1b[0m", "─".repeat(inner_width)),
        );
        push_line(
            &mut out,
            &framed_center(
                &format!(
                    "\x1b[1;38;5;222mZEN EDITOR\x1b[0m  \x1b[38;5;250mversión {APP_VERSION}\x1b[0m"
                ),
                inner_width,
                "38;5;244",
            ),
        );
        push_line(
            &mut out,
            &framed_center(
                "\x1b[38;5;109meditor de texto · terminal zen\x1b[0m",
                inner_width,
                "38;5;244",
            ),
        );
        push_line(
            &mut out,
            &format!("\x1b[38;5;244m├{}┤\x1b[0m", "─".repeat(inner_width)),
        );

        let path_text = truncate(
            &self.launcher.cwd.display().to_string(),
            inner_width.saturating_sub(13),
        );
        push_line(
            &mut out,
            &framed_left(
                &format!("\x1b[38;5;244mDIRECTORIO\x1b[0m  \x1b[38;5;250m{path_text}\x1b[0m"),
                inner_width,
                "38;5;244",
            ),
        );

        if self.launcher.cwd == self.library.documents {
            let projects = document::project_counts(&self.library.documents);
            if !projects.is_empty() {
                let summary = projects
                    .iter()
                    .take(4)
                    .map(|(name, count)| format!("{name}({count})"))
                    .collect::<Vec<_>>()
                    .join("  ");
                let summary = truncate(&summary, inner_width.saturating_sub(12));
                push_line(
                    &mut out,
                    &framed_left(
                        &format!("\x1b[38;5;244mPROYECTOS\x1b[0m  \x1b[38;5;109m{summary}\x1b[0m"),
                        inner_width,
                        "38;5;244",
                    ),
                );
            }
        }

        push_line(
            &mut out,
            &format!("\x1b[38;5;244m├{}┤\x1b[0m", "─".repeat(inner_width)),
        );
        push_line(
            &mut out,
            &framed_left(
                "\x1b[1;38;5;222mMODO DE APERTURA\x1b[0m",
                inner_width,
                "38;5;244",
            ),
        );

        for (index, (label, active)) in [
            ("Normal", !self.zen_requested),
            ("Zenmode real", self.zen_requested),
        ]
        .into_iter()
        .enumerate()
        {
            let selected_now = self.launcher.selected == index;
            let marker = if selected_now { "▶" } else { " " };
            let state = if active {
                "\x1b[1;38;5;222m●\x1b[0m"
            } else {
                "\x1b[38;5;244m○\x1b[0m"
            };
            let row = if selected_now {
                format!("\x1b[1;38;5;117m{marker}\x1b[0m  {state}  \x1b[1;38;5;255m{label}\x1b[0m")
            } else {
                format!("{marker}  {state}  \x1b[38;5;250m{label}\x1b[0m")
            };
            push_line(&mut out, &framed_left(&row, inner_width, "38;5;244"));
        }

        push_line(
            &mut out,
            &format!("\x1b[38;5;244m├{}┤\x1b[0m", "─".repeat(inner_width)),
        );
        push_line(
            &mut out,
            &framed_left("\x1b[1;38;5;222mARCHIVOS\x1b[0m", inner_width, "38;5;244"),
        );

        if self.launcher.workspace_create_project {
            push_line(
                &mut out,
                &framed_left(
                    "\x1b[1;38;5;222mNUEVA OBRA WBW\x1b[0m",
                    inner_width,
                    "38;5;244",
                ),
            );
            push_line(
                &mut out,
                &framed_left(
                    &format!("Nombre: {}\x1b[?25h", self.launcher.workspace_input),
                    inner_width,
                    "38;5;244",
                ),
            );
            push_line(
                &mut out,
                &framed_left("Enter crear · Esc cancelar", inner_width, "38;5;244"),
            );
        } else if self.launcher.workspace_project_picker {
            push_line(
                &mut out,
                &framed_left(
                    "\x1b[1;38;5;222mBIBLIOTECA WBW\x1b[0m",
                    inner_width,
                    "38;5;244",
                ),
            );
            let projects = world::list_projects(&self.library.documents);
            if projects.is_empty() {
                push_line(
                    &mut out,
                    &framed_left("(sin obras)", inner_width, "38;5;244"),
                );
            } else {
                for (index, project) in projects.iter().enumerate().take(14) {
                    let marker = if index == self.launcher.workspace_project_picker_row {
                        "▶"
                    } else {
                        " "
                    };
                    push_line(
                        &mut out,
                        &framed_left(
                            &truncate(
                                &format!("{marker} {project}"),
                                inner_width.saturating_sub(2),
                            ),
                            inner_width,
                            "38;5;244",
                        ),
                    );
                }
            }
            push_line(
                &mut out,
                &framed_left(
                    "↑↓ seleccionar · Enter abrir · N nueva obra · Esc volver",
                    inner_width,
                    "38;5;244",
                ),
            );
        } else if let Some(project) = self.launcher.workspace_project.as_ref() {
            match world::ProjectWorkspace::load_or_create(&self.library.documents, project) {
                Ok(workspace) => {
                    push_line(
                        &mut out,
                        &framed_left(
                            &format!(
                                "\x1b[1;38;5;222mWBW · {}\x1b[0m",
                                truncate(project, inner_width.saturating_sub(8))
                            ),
                            inner_width,
                            "38;5;244",
                        ),
                    );
                    if self.launcher.workspace_delete_confirm {
                        push_line(
                            &mut out,
                            &framed_left(
                                "\x1b[1;38;5;203mELIMINAR OBRA COMPLETA\x1b[0m",
                                inner_width,
                                "38;5;244",
                            ),
                        );
                        push_line(
                            &mut out,
                            &framed_left(
                                &format!("Se eliminarán el proyecto y sus documentos: {project}"),
                                inner_width,
                                "38;5;244",
                            ),
                        );
                        push_line(
                            &mut out,
                            &framed_left("Enter CONFIRMAR · Esc cancelar", inner_width, "38;5;244"),
                        );
                    } else if self.launcher.workspace_visual {
                        let section = WorldSection::ALL[self.launcher.workspace_selected];
                        push_line(
                            &mut out,
                            &framed_left(
                                &format!("\x1b[1;38;5;222m{} · VISTA\x1b[0m", section.label()),
                                inner_width,
                                "38;5;244",
                            ),
                        );
                        let lines = if section == WorldSection::Maps {
                            wbw_tools::map_preview(
                                &workspace,
                                self.launcher.workspace_row,
                                inner_width.saturating_sub(2),
                                self.launcher.workspace_visual_zoom,
                                self.launcher.workspace_visual_x,
                                self.launcher.workspace_visual_y,
                            )
                        } else if section == WorldSection::Timeline {
                            wbw_tools::timeline_preview(&workspace, inner_width.saturating_sub(2))
                        } else if section == WorldSection::Layout {
                            wbw_tools::layout_preview(&workspace, inner_width.saturating_sub(2))
                        } else {
                            wbw_tools::relationship_board(
                                &workspace,
                                inner_width.saturating_sub(2),
                                self.launcher.workspace_visual_zoom,
                                self.launcher.workspace_visual_x,
                                self.launcher.workspace_visual_y,
                                if self.launcher.workspace_visual_focus {
                                    Some(self.launcher.workspace_row)
                                } else {
                                    None
                                },
                            )
                        };
                        for line in lines.into_iter().take(22) {
                            push_line(
                                &mut out,
                                &framed_left(
                                    &truncate(&line, inner_width.saturating_sub(2)),
                                    inner_width,
                                    "38;5;244",
                                ),
                            );
                        }
                        let visual_help = if section == WorldSection::Characters {
                            "Flechas pan · Shift+flechas mover · H ocultar · F red enfocada · +/- zoom · V/Esc"
                        } else if section == WorldSection::Maps {
                            "Flechas pan · +/- zoom · [/] tipo marcador · M añadir · V/Esc"
                        } else if section == WorldSection::Layout {
                            "V/Esc volver"
                        } else {
                            "Flechas pan · +/- zoom · V/Esc volver"
                        };
                        push_line(&mut out, &framed_left(visual_help, inner_width, "38;5;244"));
                    } else if let Some(field) = self.launcher.workspace_edit_field.as_ref() {
                        push_line(
                            &mut out,
                            &framed_left(
                                &format!(
                                    "Editar {field}: {}\x1b[?25h",
                                    self.launcher.workspace_input
                                ),
                                inner_width,
                                "38;5;244",
                            ),
                        );
                        push_line(
                            &mut out,
                            &framed_left("Enter guardar · Esc cancelar", inner_width, "38;5;244"),
                        );
                    } else if self.launcher.workspace_new {
                        push_line(
                            &mut out,
                            &framed_left(
                                &format!(
                                    "Nuevo {}: {}\x1b[?25h",
                                    WorldSection::ALL[self.launcher.workspace_selected].label(),
                                    self.launcher.workspace_input
                                ),
                                inner_width,
                                "38;5;244",
                            ),
                        );
                        push_line(
                            &mut out,
                            &framed_left("Enter guardar · Esc cancelar", inner_width, "38;5;244"),
                        );
                    } else if self.launcher.workspace_record_open {
                        let section = WorldSection::ALL[self.launcher.workspace_selected];
                        let record = self
                            .launcher
                            .workspace_edit_index
                            .unwrap_or(self.launcher.workspace_row);
                        let fields = workspace.record_fields(section, record);
                        push_line(
                            &mut out,
                            &framed_left(
                                &format!("\x1b[38;5;109m{} · ficha\x1b[0m", section.label()),
                                inner_width,
                                "38;5;244",
                            ),
                        );
                        let start = self.launcher.workspace_field.saturating_sub(13);
                        for (index, row) in fields.iter().enumerate().skip(start).take(14) {
                            let marker = if index == self.launcher.workspace_field {
                                "▶"
                            } else {
                                " "
                            };
                            let line = format!("{marker} {}: {}", row.label, row.detail);
                            push_line(
                                &mut out,
                                &framed_left(
                                    &truncate(&line, inner_width.saturating_sub(2)),
                                    inner_width,
                                    "38;5;244",
                                ),
                            );
                        }
                        push_line(
                            &mut out,
                            &framed_left(
                                "Enter/E editar campo · Esc volver",
                                inner_width,
                                "38;5;244",
                            ),
                        );
                    } else if self.launcher.workspace_detail {
                        let section = WorldSection::ALL[self.launcher.workspace_selected];
                        push_line(
                            &mut out,
                            &framed_left(
                                &format!("\x1b[38;5;109m{}\x1b[0m", section.label()),
                                inner_width,
                                "38;5;244",
                            ),
                        );
                        let rows = workspace.rows(section);
                        if rows.is_empty() {
                            push_line(
                                &mut out,
                                &framed_left("(sin registros)", inner_width, "38;5;244"),
                            );
                        } else if section == WorldSection::Scenes {
                            let visible: usize = if self.launcher.workspace_scene_compact {
                                12
                            } else {
                                7
                            };
                            let start = self
                                .launcher
                                .workspace_row
                                .saturating_sub(visible.saturating_sub(1));
                            for (index, row) in rows.iter().enumerate().skip(start).take(visible) {
                                let marker = if index == self.launcher.workspace_row {
                                    "▶"
                                } else {
                                    " "
                                };
                                let fields = workspace.record_fields(section, index);
                                let get = |key: &str| {
                                    fields
                                        .iter()
                                        .find(|field| field.label == key)
                                        .map(|field| field.detail.as_str())
                                        .unwrap_or("")
                                };
                                let chapter = get("chapter");
                                let pov = get("pov");
                                let location = get("location");
                                let status = world::writing_status_label(get("status"));
                                if self.launcher.workspace_scene_compact {
                                    let line = format!(
                                        "{marker} {} · cap. {} · {} · POV {} · {}",
                                        row.label,
                                        if chapter.is_empty() { "—" } else { chapter },
                                        status,
                                        if pov.is_empty() { "—" } else { pov },
                                        if location.is_empty() { "—" } else { location }
                                    );
                                    push_line(
                                        &mut out,
                                        &framed_left(
                                            &truncate(&line, inner_width.saturating_sub(2)),
                                            inner_width,
                                            "38;5;244",
                                        ),
                                    );
                                } else {
                                    let head = format!(
                                        "{marker} ┌ {}  [cap. {} · {}]",
                                        row.label,
                                        if chapter.is_empty() { "—" } else { chapter },
                                        status
                                    );
                                    let meta = format!(
                                        "  └ POV: {} · Lugar: {}",
                                        if pov.is_empty() { "—" } else { pov },
                                        if location.is_empty() { "—" } else { location }
                                    );
                                    push_line(
                                        &mut out,
                                        &framed_left(
                                            &truncate(&head, inner_width.saturating_sub(2)),
                                            inner_width,
                                            "38;5;244",
                                        ),
                                    );
                                    push_line(
                                        &mut out,
                                        &framed_left(
                                            &truncate(&meta, inner_width.saturating_sub(2)),
                                            inner_width,
                                            "38;5;244",
                                        ),
                                    );
                                }
                            }
                        } else {
                            let start = self.launcher.workspace_row.saturating_sub(12);
                            for (index, row) in rows.iter().enumerate().skip(start).take(14) {
                                let marker = if index == self.launcher.workspace_row {
                                    "▶"
                                } else {
                                    " "
                                };
                                let detail = if row.detail.is_empty() {
                                    String::new()
                                } else {
                                    format!(" · {}", row.detail)
                                };
                                let line = format!("{marker} {}{}", row.label, detail);
                                push_line(
                                    &mut out,
                                    &framed_left(
                                        &truncate(&line, inner_width.saturating_sub(2)),
                                        inner_width,
                                        "38;5;244",
                                    ),
                                );
                            }
                        }
                        if section.is_record_list() {
                            let extra = if section == WorldSection::Media {
                                " · A adjuntar"
                            } else {
                                ""
                            };
                            let visual = if matches!(
                                section,
                                WorldSection::Characters
                                    | WorldSection::Relationships
                                    | WorldSection::Maps
                                    | WorldSection::Timeline
                            ) {
                                " · V vista"
                            } else {
                                ""
                            };
                            let review = if section == WorldSection::Review {
                                " · T revisar"
                            } else {
                                ""
                            };
                            let open = if matches!(
                                section,
                                WorldSection::Media | WorldSection::References
                            ) {
                                " · O abrir"
                            } else {
                                ""
                            };
                            let writing_status = if section == WorldSection::Scenes {
                                " · F ficha · S estado"
                            } else {
                                ""
                            };
                            let compact = if section == WorldSection::Scenes {
                                " · C compacto"
                            } else {
                                ""
                            };
                            let import = if section == WorldSection::References {
                                " · I importar"
                            } else {
                                ""
                            };
                            push_line(
                                &mut out,
                                &framed_left(
                                    &format!(
                                        "N nuevo · Enter {} · R renombrar · D eliminar · Ctrl+↑↓ mover{extra}{visual}{review}{open}{writing_status}{compact}{import} · P PDF · Esc volver",
                                        if section == WorldSection::Scenes { "abrir" } else { "ficha" }
                                    ),
                                    inner_width,
                                    "38;5;244",
                                ),
                            );
                        } else if section == WorldSection::Manuscript {
                            push_line(
                                &mut out,
                                &framed_left(
                                    "N capítulo · I importar TXT/MD/DOCX · F ficha · S estado · Enter abrir · D eliminar · Ctrl+↑↓ reordenar · P PDF · Esc",
                                    inner_width,
                                    "38;5;244",
                                ),
                            );
                        } else if section == WorldSection::Layout {
                            push_line(
                                &mut out,
                                &framed_left(
                                    "1 Editorial · 2 Amplia · 3 Bolsillo · 4 Fantasía · 5 Crónica · 6 Personalizada · V previsualizar · Enter editar",
                                    inner_width,
                                    "38;5;244",
                                ),
                            );
                        } else if section == WorldSection::Settings {
                            push_line(
                                &mut out,
                                &framed_left(
                                    "1 Dark · 2 Gruvbox · 3 Papel · 4 Custom · Enter editar",
                                    inner_width,
                                    "38;5;244",
                                ),
                            );
                        } else if section == WorldSection::Project {
                            push_line(
                                &mut out,
                                &framed_left(
                                    "Enter editar campo · A adjuntar portada/banner/icono · Esc volver",
                                    inner_width,
                                    "38;5;244",
                                ),
                            );
                        } else {
                            push_line(
                                &mut out,
                                &framed_left("Enter abrir · Esc volver", inner_width, "38;5;244"),
                            );
                        }
                    } else {
                        let summary = workspace.summary();
                        for (index, section) in WorldSection::ALL.iter().copied().enumerate() {
                            let marker = if index == self.launcher.workspace_selected {
                                "▶"
                            } else {
                                " "
                            };
                            let count = summary.count(section);
                            let suffix = if section == WorldSection::Statistics {
                                format!("{count} palabras")
                            } else {
                                format!("{count}")
                            };
                            let row = format!("{marker} {:<24} {}", section.label(), suffix);
                            push_line(
                                &mut out,
                                &framed_left(
                                    &truncate(&row, inner_width.saturating_sub(2)),
                                    inner_width,
                                    "38;5;244",
                                ),
                            );
                        }
                        push_line(
                            &mut out,
                            &framed_left(
                                "↑↓ seleccionar · Enter abrir · B .wbw · I importar · P PDF · K copia/Drive · X eliminar · Esc archivos",
                                inner_width,
                                "38;5;244",
                            ),
                        );
                    }
                }
                Err(error) => {
                    push_line(
                        &mut out,
                        &framed_left(&format!("WBW: {error}"), inner_width, "38;5;244"),
                    );
                }
            }
        } else if let Some(source) = self.launcher.exporting.as_ref() {
            let source_name = source
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("Documento");
            push_line(&mut out, &framed_left("", inner_width, "38;5;244"));
            push_line(
                &mut out,
                &framed_left(
                    &format!(
                        "\x1b[1;38;5;222mEXPORTAR\x1b[0m  \x1b[38;5;250m{}\x1b[0m",
                        truncate(source_name, inner_width.saturating_sub(12))
                    ),
                    inner_width,
                    "38;5;244",
                ),
            );
            for index in 0..6 {
                let scope = if index < 3 {
                    ExportScope::Document
                } else {
                    ExportScope::Project
                };
                let export_format = ExportFormat::ALL[index % 3];
                let selected = self.launcher.export_selected == index;
                let marker = if selected { "▶" } else { " " };
                let row = format!("{marker}  {:<9} {}", scope.label(), export_format.label());
                let row = if selected {
                    format!("\x1b[1;38;5;117m{row}\x1b[0m")
                } else {
                    format!("\x1b[38;5;250m{row}\x1b[0m")
                };
                push_line(&mut out, &framed_left(&row, inner_width, "38;5;244"));
            }
            push_line(
                &mut out,
                &framed_left(
                    "\x1b[38;5;244m↑↓ seleccionar  ·  Enter exportar  ·  Esc cancelar\x1b[0m",
                    inner_width,
                    "38;5;244",
                ),
            );
        } else if self.launcher.project_editing.is_some() {
            push_line(&mut out, &framed_left("", inner_width, "38;5;244"));
            push_line(
                &mut out,
                &framed_left(
                    "\x1b[1;38;5;222mPROYECTO / CAPÍTULO\x1b[0m",
                    inner_width,
                    "38;5;244",
                ),
            );
            if self.launcher.project_stage == 0 {
                push_line(
                    &mut out,
                    &framed_left(
                        &format!(
                            "\x1b[38;5;250mProyecto (nuevo o existente):\x1b[0m {}\x1b[?25h",
                            self.launcher.project_name
                        ),
                        inner_width,
                        "38;5;244",
                    ),
                );
                push_line(
                    &mut out,
                    &framed_left("Enter: capítulo  ·  Esc cancelar", inner_width, "38;5;244"),
                );
            } else {
                push_line(
                    &mut out,
                    &framed_left(
                        &format!(
                            "\x1b[38;5;250mCapítulo (vacío = documento):\x1b[0m {}\x1b[?25h",
                            self.launcher.project_chapter
                        ),
                        inner_width,
                        "38;5;244",
                    ),
                );
                push_line(
                    &mut out,
                    &framed_left("Enter: guardar  ·  Esc cancelar", inner_width, "38;5;244"),
                );
            }
        } else if self.launcher.creating_folder {
            push_line(&mut out, &framed_left("", inner_width, "38;5;244"));
            push_line(
                &mut out,
                &framed_left(
                    &format!("\x1b[1;38;5;222m{ICON_FOLDER}\x1b[0m   NUEVA CARPETA"),
                    inner_width,
                    "38;5;244",
                ),
            );
            push_line(
                &mut out,
                &framed_left(
                    &format!(
                        "\x1b[38;5;250mNombre:\x1b[0m {}\x1b[?25h",
                        self.launcher.new_name
                    ),
                    inner_width,
                    "38;5;244",
                ),
            );
            push_line(&mut out, &framed_left("", inner_width, "38;5;244"));
            push_line(
                &mut out,
                &framed_left(
                    "\x1b[38;5;244mEnter crear  ·  Esc cancelar\x1b[0m",
                    inner_width,
                    "38;5;244",
                ),
            );
        } else if self.launcher.creating {
            push_line(&mut out, &framed_left("", inner_width, "38;5;244"));
            push_line(
                &mut out,
                &framed_left(
                    &format!("\x1b[1;38;5;222m{ICON_DOCUMENT}\x1b[0m   NUEVO ARCHIVO"),
                    inner_width,
                    "38;5;244",
                ),
            );
            push_line(
                &mut out,
                &framed_left(
                    &format!(
                        "\x1b[38;5;250mNombre:\x1b[0m {}\x1b[?25h",
                        self.launcher.new_name
                    ),
                    inner_width,
                    "38;5;244",
                ),
            );
            push_line(&mut out, &framed_left("", inner_width, "38;5;244"));
            push_line(
                &mut out,
                &framed_left(
                    "\x1b[38;5;244mEnter crear  ·  Esc cancelar\x1b[0m",
                    inner_width,
                    "38;5;244",
                ),
            );
        } else {
            let chrome_rows = 16usize;
            let available = (rows as usize).saturating_sub(chrome_rows).max(3);
            let selected = self.launcher.selected;
            let total = self.launcher.entries.len() + 1;
            let file_selected = selected.saturating_sub(2);
            let start = file_selected.saturating_sub(available.saturating_sub(1) / 2);
            let end = (start + available).min(total);

            for index in start..end {
                if index == 0 {
                    let selected_now = selected == 2;
                    let marker = if selected_now { "▶" } else { " " };
                    let line = format!(
                        "{}{} \x1b[38;5;222m{ICON_DOCUMENT}\x1b[0m   Nuevo archivo",
                        if selected_now { "\x1b[1;38;5;222m" } else { "" },
                        marker
                    );
                    let line = if selected_now {
                        format!("{line}\x1b[0m")
                    } else {
                        line
                    };
                    push_line(&mut out, &framed_left(&line, inner_width, "38;5;244"));
                    continue;
                }

                if let Some(entry) = self.launcher.entries.get(index - 1) {
                    let selected_now = selected == index + 2;
                    let marker = if selected_now { "▶" } else { " " };
                    let suffix = if entry.directory { "/" } else { "" };
                    let (icon, icon_color) = file_icon(entry);
                    let metadata_suffix = entry
                        .metadata
                        .as_ref()
                        .map(|metadata| {
                            let mut parts = Vec::new();
                            if !metadata.project.trim().is_empty() {
                                parts.push(metadata.project.clone());
                            }
                            if let Some(chapter) = metadata.chapter_label() {
                                parts.push(chapter);
                            }
                            if parts.is_empty() {
                                String::new()
                            } else {
                                format!("  [{}]", parts.join(" · "))
                            }
                        })
                        .unwrap_or_default();
                    let max_name = inner_width.saturating_sub(8);
                    let name = truncate(
                        &format!("{}{suffix}{metadata_suffix}", entry.name),
                        max_name,
                    );
                    let row = if selected_now {
                        format!(
                            "\x1b[1;38;5;117m{marker}\x1b[0m  \x1b[{icon_color}m{icon}\x1b[0m   \x1b[1;38;5;255m{name}\x1b[0m"
                        )
                    } else {
                        format!(
                            "{marker}  \x1b[{icon_color}m{icon}\x1b[0m   \x1b[38;5;250m{name}\x1b[0m"
                        )
                    };
                    push_line(&mut out, &framed_left(&row, inner_width, "38;5;244"));
                }
            }
        }

        push_line(
            &mut out,
            &format!("\x1b[38;5;244m├{}┤\x1b[0m", "─".repeat(inner_width)),
        );
        if let Some(message) = self.launcher.message.as_deref() {
            let message = truncate(message, inner_width.saturating_sub(2));
            push_line(
                &mut out,
                &framed_left(
                    &format!("\x1b[38;5;203m{message}\x1b[0m"),
                    inner_width,
                    "38;5;244",
                ),
            );
        } else if !self.launcher.creating && self.launcher.exporting.is_none() {
            push_line(
                &mut out,
                &framed_left(
                    "\x1b[38;5;244m↑↓ seleccionar  Enter abrir  N nuevo  F carpeta  P proyecto  W biblioteca WBW  J nueva obra  I importar  E exportar  F11 maximizar  Backspace subir  R refrescar\x1b[0m",
                    inner_width,
                    "38;5;244",
                ),
            );
        }
        push_last_line(
            &mut out,
            &format!("\x1b[38;5;244m╰{}╯\x1b[0m", "─".repeat(inner_width)),
        );
        self.parser.process(out.as_bytes());
        self.dirty = true;
    }

    fn render_reference_picker(&mut self) {
        let Some((_, rows, selected)) = self.reference_picker.clone() else {
            return;
        };
        self.reset_parser();
        let (cols, terminal_rows) = self.terminal_size();
        let width = cols as usize;
        let frame_width = width.saturating_sub(10).clamp(44, 84);
        let inner = frame_width.saturating_sub(2);
        let mut out = String::from("\x1b[2J\x1b[H\x1b[?25l");
        push_line(
            &mut out,
            &format!("\x1b[38;5;244m╭{}╮\x1b[0m", "─".repeat(inner)),
        );
        push_line(
            &mut out,
            &framed_left(
                "\x1b[1;38;5;222mREFERENCIA SEMÁNTICA\x1b[0m",
                inner,
                "38;5;244",
            ),
        );
        for (index, (_, label)) in rows
            .iter()
            .enumerate()
            .take((terminal_rows as usize).saturating_sub(5).min(16))
        {
            let marker = if index == selected { "▶" } else { " " };
            push_line(
                &mut out,
                &framed_left(
                    &truncate(&format!("{marker} {label}"), inner.saturating_sub(2)),
                    inner,
                    "38;5;244",
                ),
            );
        }
        push_line(
            &mut out,
            &framed_left(
                "↑↓ seleccionar · Enter insertar · Esc cancelar",
                inner,
                "38;5;244",
            ),
        );
        push_last_line(
            &mut out,
            &format!("\x1b[38;5;244m╰{}╯\x1b[0m", "─".repeat(inner)),
        );
        self.parser.process(out.as_bytes());
        self.dirty = true;
    }

    fn terminal_cell_at(&self, x: f32, y: f32) -> Option<(u16, u16)> {
        let scale = self.scale.max(0.5);
        let px = x * scale;
        let py = y * scale;
        let (left, top, cell_width, cell_height) = self.geometry();
        if px < left || py < top || cell_width <= 0.0 || cell_height <= 0.0 {
            return None;
        }
        let col = ((px - left) / cell_width).floor() as u16;
        let row = ((py - top) / cell_height).floor() as u16;
        let (rows, cols) = self.parser.screen().size();
        (row < rows && col < cols).then_some((row, col))
    }

    fn terminal_cell_has_text(&self, x: f32, y: f32) -> bool {
        let Some((row, col)) = self.terminal_cell_at(x, y) else {
            return false;
        };
        self.parser
            .screen()
            .cell(row, col)
            .is_some_and(|cell| !cell.is_wide_continuation() && !cell.contents().is_empty())
    }

    fn terminal_pointer(&mut self, x: f32, y: f32, kind: i32) {
        if self.pomodoro_break {
            return;
        }
        let Some((row, col)) = self.terminal_cell_at(x, y) else {
            return;
        };
        let Some(editor) = self.editor.as_ref() else {
            return;
        };
        let column = col as usize + 1;
        let line = row as usize + 1;
        if kind == 3 {
            let win32 = editor.win32_input();
            let _ = editor.send_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), win32);
            let _ = editor.send_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), win32);
            self.dirty = true;
            return;
        }
        let report = match kind {
            0 => format!("\x1b[<0;{column};{line}M"),
            1 => format!("\x1b[<0;{column};{line}m"),
            2 => format!("\x1b[<32;{column};{line}M"),
            _ => return,
        };
        let _ = editor.write_reply(report.as_bytes());
        self.dirty = true;
    }

    fn terminal_scroll(&mut self, x: f32, y: f32, delta_y: f32) {
        let Some((row, col)) = self.terminal_cell_at(x, y) else {
            return;
        };
        let Some(editor) = self.editor.as_ref() else {
            return;
        };
        let button = if delta_y < 0.0 { 64 } else { 65 };
        let column = col as usize + 1;
        let line = row as usize + 1;
        let report = format!("\x1b[<{button};{column};{line}M");
        let _ = editor.write_reply(report.as_bytes());
        self.dirty = true;
    }

    fn render(&mut self) -> Image {
        let width = self.width.max(1);
        let height = self.height.max(1);
        let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
        let pixels = buffer.make_mut_slice();
        pixels.fill(Rgba8Pixel {
            r: BG.0,
            g: BG.1,
            b: BG.2,
            a: 255,
        });

        if let Some(page) = self.page_visual() {
            let page_x = page.x.round() as i32;
            let page_y = page.y.round() as i32;
            let page_w = page.width.round() as i32;
            let page_h = page.height.round() as i32;
            fill_rect(
                pixels,
                (width, height),
                (page_x, page_y, page_w, page_h),
                PAGE_BG,
            );
            fill_rect(
                pixels,
                (width, height),
                (page_x, page_y, 1, page_h),
                PAGE_EDGE,
            );
            fill_rect(
                pixels,
                (width, height),
                (page_x + page_w - 1, page_y, 1, page_h),
                PAGE_EDGE,
            );
            let left_guide = (page.x + page.margin_left).round() as i32;
            let right_guide = (page.x + page.width - page.margin_right).round() as i32;
            fill_rect(
                pixels,
                (width, height),
                (left_guide - 1, page_y, 1, page_h),
                PAGE_MARGIN,
            );
            fill_rect(
                pixels,
                (width, height),
                (right_guide, page_y, 1, page_h),
                PAGE_MARGIN,
            );
        }

        let screen = self.parser.screen();
        let native_document = self
            .current_file
            .as_ref()
            .filter(|path| document::is_native_path(path))
            .and_then(|path| document::read(path).ok());
        let format_overlay = native_document
            .as_ref()
            .map(|document| native_format_overlay(screen, document))
            .unwrap_or_default();
        let alignment_offsets = native_document
            .as_ref()
            .map(|document| native_alignment_offsets(screen, document))
            .unwrap_or_default();
        let (rows, cols) = screen.size();
        let cursor = screen.cursor_position();
        let cursor_on = !screen.hide_cursor();
        let scale = self.scale.max(0.5);
        let (left_pad, top_pad, cell_width, cell_height) = self.geometry();
        let page_zoom = self.page_visual().map(|page| page.zoom).unwrap_or(1.0);
        let font_px = (FONT_SIZE * scale * page_zoom).round().max(7.0);
        let font_key = font_px.round() as u16;

        for row in 0..rows {
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }

                let overlay_style = format_overlay.get(&(row, col)).copied().unwrap_or_default();
                let mut fg = overlay_style
                    .foreground
                    .map(palette_color)
                    .unwrap_or_else(|| terminal_color(cell.fgcolor(), FG));
                let mut bg = overlay_style
                    .background
                    .map(palette_color)
                    .unwrap_or_else(|| terminal_color(cell.bgcolor(), BG));
                let mut paint_background = overlay_style.background.is_some()
                    || !matches!(cell.bgcolor(), vt100::Color::Default)
                    || cell.inverse();
                if cell.inverse() {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if cursor_on && cursor == (row, col) {
                    fg = BG;
                    bg = CURSOR;
                    paint_background = true;
                }

                let align_columns = alignment_offsets.get(&(row, col)).copied().unwrap_or(0.0);
                let x = (left_pad + (col as f32 + align_columns) * cell_width).round() as i32;
                let y = (top_pad + row as f32 * cell_height).round() as i32;
                let wide = if cell.is_wide() { 2.0 } else { 1.0 };
                let w = (cell_width * wide).ceil() as i32;
                let h = cell_height.ceil() as i32;
                if paint_background {
                    fill_rect(pixels, (width, height), (x, y, w, h), bg);
                }

                let content = cell.contents();
                if content.is_empty() {
                    continue;
                }

                let mut pen_x = x;
                let baseline = y + (cell_height * 0.80).round() as i32;
                for ch in content.chars() {
                    if let Some(icon) = terminal_icon(ch) {
                        draw_terminal_icon(
                            pixels,
                            (width, height),
                            (pen_x, y),
                            (cell_width, cell_height),
                            icon,
                            fg,
                        );
                        pen_x += (cell_width * 2.0).round() as i32;
                        continue;
                    }

                    let key = (ch, font_key);
                    if !self.glyphs.contains_key(&key) {
                        let (metrics, alpha) = self.font.rasterize(ch, font_px);
                        self.glyphs.insert(key, Glyph { metrics, alpha });
                    }

                    if let Some(glyph) = self.glyphs.get(&key) {
                        draw_glyph(
                            pixels,
                            (width, height),
                            pen_x,
                            baseline,
                            glyph,
                            fg,
                            cell.italic() || overlay_style.italic,
                        );
                        if cell.bold() || overlay_style.bold {
                            draw_glyph(
                                pixels,
                                (width, height),
                                pen_x + scale.max(1.0).round() as i32,
                                baseline,
                                glyph,
                                fg,
                                cell.italic() || overlay_style.italic,
                            );
                        }
                        pen_x += glyph.metrics.advance_width.round() as i32;
                    }
                }

                if cell.underline() || overlay_style.underline {
                    let thickness = scale.round().max(1.0) as i32;
                    let underline_y = (baseline + thickness).min(y + h - thickness);
                    fill_rect(pixels, (width, height), (x, underline_y, w, thickness), fg);
                }
                if overlay_style.strikethrough {
                    let thickness = scale.round().max(1.0) as i32;
                    let strike_y = y + (cell_height * 0.48).round() as i32;
                    fill_rect(pixels, (width, height), (x, strike_y, w, thickness), fg);
                }
            }
        }

        if let Some(document) = native_document.as_ref() {
            let (gutter_cols, visual_numbers) = visual_line_numbers(screen, document);
            if gutter_cols >= 4 {
                let number_left = 1u16;
                let number_right = gutter_cols.saturating_sub(1);
                for (row, number) in visual_numbers {
                    let y = (top_pad + row as f32 * cell_height).round() as i32;
                    let x = (left_pad + number_left as f32 * cell_width).round() as i32;
                    let w = ((number_right - number_left) as f32 * cell_width).ceil() as i32;
                    let h = cell_height.ceil() as i32;
                    fill_rect(pixels, (width, height), (x, y, w, h), BG);
                    let label = number.to_string();
                    let start_col = number_right.saturating_sub(label.chars().count() as u16);
                    let fg = if cursor_on && cursor.0 == row {
                        CURSOR
                    } else {
                        Rgb(0x66, 0x66, 0x66)
                    };
                    let baseline = y + (cell_height * 0.80).round() as i32;
                    for (offset, ch) in label.chars().enumerate() {
                        let key = (ch, font_key);
                        if !self.glyphs.contains_key(&key) {
                            let (metrics, alpha) = self.font.rasterize(ch, font_px);
                            self.glyphs.insert(key, Glyph { metrics, alpha });
                        }
                        if let Some(glyph) = self.glyphs.get(&key) {
                            let gx = (left_pad + (start_col as usize + offset) as f32 * cell_width)
                                .round() as i32;
                            draw_glyph(pixels, (width, height), gx, baseline, glyph, fg, false);
                        }
                    }
                }
            }
        }

        self.dirty = false;
        Image::from_rgba8_premultiplied(buffer)
    }
}

#[cfg(test)]
mod native_format_overlay_tests {
    use super::*;
    use serde_json::json;

    fn document_with_run(body: &str, run: serde_json::Value) -> document::HsstDocument {
        document::HsstDocument {
            metadata: document::DocumentMetadata::new("test"),
            body: body.to_owned(),
            formatting: json!({"version": 1, "unit": "utf8-byte", "runs": [run]}),
        }
    }

    #[test]
    fn maps_bold_from_hsst_metadata_to_visible_helix_cells() {
        let mut parser = vt100::Parser::new(4, 40, 0);
        parser.process(b"  1  NEGRITA texto\r\n  2  normal");
        let doc = document_with_run(
            "NEGRITA texto\nnormal",
            json!({"start": 0, "end": 7, "bold": true}),
        );
        let overlay = native_format_overlay(parser.screen(), &doc);
        assert!((5..12).all(|col| overlay.get(&(0, col)).is_some_and(|style| style.bold)));
    }

    #[test]
    fn maps_font_and_background_colors_without_semantic_tokens() {
        let mut parser = vt100::Parser::new(3, 40, 0);
        parser.process(b"  1  ROJO FONDO");
        let doc = document::HsstDocument {
            metadata: document::DocumentMetadata::new("test"),
            body: "ROJO FONDO".to_owned(),
            formatting: json!({
                "version": 1,
                "unit": "utf8-byte",
                "runs": [
                    {"start": 0, "end": 4, "foreground": "red"},
                    {"start": 5, "end": 10, "background": "yellow"}
                ]
            }),
        };
        let overlay = native_format_overlay(parser.screen(), &doc);
        assert!((5..9).all(|col| {
            overlay
                .get(&(0, col))
                .is_some_and(|style| style.foreground == Some(crate::format::PaletteColor::Red))
        }));
        assert!((10..15).all(|col| {
            overlay
                .get(&(0, col))
                .is_some_and(|style| style.background == Some(crate::format::PaletteColor::Yellow))
        }));
    }
}

#[cfg(windows)]
#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: HWND,
        attribute: u32,
        value: *const std::ffi::c_void,
        value_size: u32,
    ) -> i32;
}

#[cfg(windows)]
unsafe fn enable_native_rounded_corners(hwnd: HWND) {
    // Windows 11 DWM: keep native rounded corners, but suppress the system
    // border itself. DWMWA_COLOR_NONE is explicitly supported for this
    // rounded-without-border case; no transparency mask or fake clipping.
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWCP_ROUND: u32 = 2;
    const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
    let preference = DWMWCP_ROUND;
    let border = DWMWA_COLOR_NONE;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&preference as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&border as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

#[cfg(windows)]
fn slint_hwnd(ui: &ZenWindow) -> Option<HWND> {
    let handle = ui.window().window_handle();
    let window_handle = handle.window_handle().ok()?;
    let RawWindowHandle::Win32(win32) = window_handle.as_raw() else {
        return None;
    };
    Some(win32.hwnd.get() as HWND)
}

#[cfg(windows)]
fn native_client_size(hwnd: HWND) -> Option<(u32, u32)> {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let ok = unsafe { GetClientRect(hwnd, &mut rect) };
    if ok == 0 {
        return None;
    }
    Some((
        (rect.right - rect.left).max(1) as u32,
        (rect.bottom - rect.top).max(1) as u32,
    ))
}

#[cfg(windows)]
unsafe fn focus_native_window(hwnd: HWND) {
    unsafe {
        let foreground = GetForegroundWindow();
        let current_thread = GetCurrentThreadId();
        let foreground_thread = if foreground.is_null() {
            0
        } else {
            GetWindowThreadProcessId(foreground, std::ptr::null_mut())
        };
        let attached = foreground_thread != 0
            && foreground_thread != current_thread
            && AttachThreadInput(current_thread, foreground_thread, 1) != 0;
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
        SetActiveWindow(hwnd);
        SetFocus(hwnd);
        if attached {
            AttachThreadInput(current_thread, foreground_thread, 0);
        }
    }
}

#[cfg(windows)]
unsafe fn set_zen_maximized(hwnd: HWND, enabled: bool) {
    unsafe {
        ShowWindow(hwnd, if enabled { SW_MAXIMIZE } else { SW_RESTORE });
        focus_native_window(hwnd);
        if !enabled {
            enable_native_rounded_corners(hwnd);
        }
    }
}

pub fn run(initial: Option<PathBuf>, zen_requested: bool) -> Result<()> {
    BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("femtovg".into())
        .with_winit_window_attributes_hook(|attributes| attributes.with_decorations(false))
        .select()
        .map_err(|error| anyhow::anyhow!("No se pudo inicializar Winit/FemtoVG: {error}"))?;

    let model = std::rc::Rc::new(std::cell::RefCell::new(TerminalModel::new(
        initial,
        zen_requested,
    )?));
    let ui = ZenWindow::new()?;
    ui.set_version_text(format!("v{APP_VERSION}").into());

    {
        let model = model.clone();
        let weak = ui.as_weak();
        ui.on_key_input(move |text, ctrl, alt, shift| {
            {
                let mut model = model.borrow_mut();
                handle_key(&mut model, text.as_str(), ctrl, alt, shift);
            }
            if let Some(ui) = weak.upgrade() {
                let model = model.borrow();
                ui.set_zen_active(model.zen_engaged());
                ui.set_editor_active(model.editor.is_some());
                ui.set_pomodoro_prompt(model.pomodoro_offer);
                ui.set_pomodoro_break(model.pomodoro_break);
                ui.set_pomodoro_text(model.pomodoro_label().into());
                ui.set_word_count_text(format!("{} PAL", model.word_count).into());
            }
        });
    }
    {
        let model = model.clone();
        ui.on_terminal_cell_has_text(move |x, y| model.borrow().terminal_cell_has_text(x, y));
    }
    {
        let model = model.clone();
        ui.on_terminal_pointer(move |x, y, kind| {
            model.borrow_mut().terminal_pointer(x, y, kind);
        });
    }
    {
        let model = model.clone();
        ui.on_terminal_scroll(move |x, y, delta_y| {
            model.borrow_mut().terminal_scroll(x, y, delta_y);
        });
    }
    {
        let model = model.clone();
        let weak = ui.as_weak();
        ui.on_toggle_zen(move || {
            let zen = {
                let mut model = model.borrow_mut();
                model.toggle_editor_zen();
                model.zen_engaged()
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_zen_active(zen);
            }
        });
    }
    {
        let model = model.clone();
        let weak = ui.as_weak();
        ui.on_start_pomodoro(move || {
            {
                model.borrow_mut().start_pomodoro();
            }
            if let Some(ui) = weak.upgrade() {
                let model = model.borrow();
                ui.set_pomodoro_break(model.pomodoro_break);
                ui.set_pomodoro_text(model.pomodoro_label().into());
            }
        });
    }
    {
        let model = model.clone();
        ui.on_insert_symbol(move |symbol| {
            model.borrow_mut().insert_symbol(symbol.as_str());
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_close_window(move || {
            if let Some(ui) = weak.upgrade() {
                let _ = ui.hide();
            }
            let _ = slint::quit_event_loop();
        });
    }

    {
        let model = model.borrow();
        let zen = model.zen_engaged();
        ui.set_zen_active(zen);
        ui.set_editor_active(model.editor.is_some());
        ui.set_pomodoro_prompt(model.pomodoro_offer);
        ui.set_pomodoro_break(model.pomodoro_break);
        ui.set_pomodoro_text(model.pomodoro_label().into());
        ui.set_word_count_text(format!("{} PAL", model.word_count).into());
        #[cfg(not(windows))]
        ui.window().set_fullscreen(zen);
    }

    ui.show()?;

    #[cfg(windows)]
    if let Some(hwnd) = slint_hwnd(&ui) {
        unsafe {
            enable_native_rounded_corners(hwnd);
            if model.borrow().zen_engaged() {
                set_zen_maximized(hwnd, true);
            } else {
                focus_native_window(hwnd);
            }
        }
    }

    let weak = ui.as_weak();
    let timer = Timer::default();
    let last_zen = std::rc::Rc::new(std::cell::Cell::new(false));
    {
        let model = model.clone();
        let last_zen = last_zen.clone();
        timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let size = ui.window().size();
            let scale = ui.window().scale_factor();
            #[cfg(windows)]
            let (actual_width, actual_height) = slint_hwnd(&ui)
                .and_then(native_client_size)
                .unwrap_or((size.width, size.height));
            #[cfg(not(windows))]
            let (actual_width, actual_height) = (size.width, size.height);
            let mut model = model.borrow_mut();
            model.resize(actual_width, actual_height, scale);
            model.tick();

            let zen = model.zen_engaged();
            ui.set_editor_active(model.editor.is_some());
            ui.set_pomodoro_prompt(model.pomodoro_offer);
            ui.set_pomodoro_break(model.pomodoro_break);
            ui.set_pomodoro_text(model.pomodoro_label().into());
            ui.set_word_count_text(format!("{} PAL", model.word_count).into());
            ui.set_zen_active(zen);
            if zen != last_zen.get() {
                ui.set_zen_active(zen);
                #[cfg(not(windows))]
                ui.window().set_fullscreen(zen);
                #[cfg(windows)]
                if let Some(hwnd) = slint_hwnd(&ui) {
                    unsafe {
                        set_zen_maximized(hwnd, zen);
                    }
                }
                last_zen.set(zen);
                model.dirty = true;
            }

            #[cfg(windows)]
            if let Some(hwnd) = slint_hwnd(&ui) {
                unsafe {
                    if !zen {
                        enable_native_rounded_corners(hwnd);
                    }
                }
            }

            if model.dirty {
                ui.set_terminal_image(model.render());
            }
        });
    }

    slint::run_event_loop()?;
    timer.stop();
    Ok(())
}

fn status_position(status: &str) -> Option<(usize, usize)> {
    status.split_whitespace().rev().find_map(|token| {
        let (line, column) = token.split_once(':')?;
        Some((line.parse::<usize>().ok()?, column.parse::<usize>().ok()?))
    })
}

fn status_line_number(status: &str) -> Option<usize> {
    status_position(status).map(|(line, _)| line)
}

fn paths_equivalent(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn control_pressed(reported: bool) -> bool {
    if reported {
        return true;
    }
    #[cfg(windows)]
    unsafe {
        (GetAsyncKeyState(0x11) as u16 & 0x8000) != 0
    }
    #[cfg(not(windows))]
    false
}

fn bridged_editor_shortcut(key: KeyEvent) -> Option<KeyCode> {
    if !key.modifiers.contains(KeyModifiers::CONTROL) || key.modifiers.contains(KeyModifiers::ALT) {
        return None;
    }
    if key.modifiers.contains(KeyModifiers::SHIFT)
        && matches!(
            key.code,
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down
        )
    {
        return None;
    }
    match key.code {
        KeyCode::Char('z') | KeyCode::Char('Z') if key.modifiers.contains(KeyModifiers::SHIFT) => {
            Some(KeyCode::F(18))
        }
        KeyCode::Char('z') | KeyCode::Char('Z') => Some(KeyCode::F(17)),
        KeyCode::Char('y') | KeyCode::Char('Y') => Some(KeyCode::F(18)),
        KeyCode::Char('a') | KeyCode::Char('A') => Some(KeyCode::F(19)),
        KeyCode::Char('c') | KeyCode::Char('C') => Some(KeyCode::F(23)),
        KeyCode::Char('x') | KeyCode::Char('X') => Some(KeyCode::F(24)),
        KeyCode::Left => Some(KeyCode::F(13)),
        KeyCode::Right => Some(KeyCode::F(14)),
        KeyCode::Backspace => Some(KeyCode::F(15)),
        KeyCode::Delete => Some(KeyCode::F(16)),
        _ => None,
    }
}

fn handle_key(model: &mut TerminalModel, text: &str, ctrl: bool, alt: bool, shift: bool) {
    use slint::platform::Key;

    if model.splash_active {
        model.finish_splash();
        return;
    }

    if [
        Key::Shift,
        Key::ShiftR,
        Key::Control,
        Key::ControlR,
        Key::Alt,
        Key::AltGr,
        Key::Meta,
        Key::MetaR,
        Key::CapsLock,
    ]
    .into_iter()
    .any(|key| key_is(text, key))
    {
        return;
    }

    let ctrl = control_pressed(ctrl);

    // AltGr is represented as Alt (and on Windows often Control+Alt) by winit.
    // Keep Alt+D intact and add AltGr/Alt + '-' as the natural em-dash shortcut.
    if model.editor.is_some() && alt && matches!(text, "-" | "_") {
        model.insert_symbol("—");
        return;
    }

    let mut modifiers = KeyModifiers::NONE;
    if ctrl {
        modifiers |= KeyModifiers::CONTROL;
    }
    if alt {
        modifiers |= KeyModifiers::ALT;
    }
    if shift {
        modifiers |= KeyModifiers::SHIFT;
    }

    if let Some(code) = raw_key_code(text, shift) {
        model.key_event(KeyEvent::new(code, modifiers));
        return;
    }

    if let Some(ch) = text.chars().next()
        && text.chars().count() == 1
        && ('\x01'..='\x1a').contains(&ch)
    {
        modifiers |= KeyModifiers::CONTROL;
        let letter = (ch as u8 + b'a' - 1) as char;
        model.key_event(KeyEvent::new(KeyCode::Char(letter), modifiers));
    }
}

fn key_is(text: &str, key: slint::platform::Key) -> bool {
    let encoded: SharedString = key.into();
    text == encoded.as_str()
}

fn raw_key_code(text: &str, shift: bool) -> Option<KeyCode> {
    use slint::platform::Key;
    match text {
        "\r" | "\n" => return Some(KeyCode::Enter),
        "\x1b" => return Some(KeyCode::Esc),
        "\x08" => return Some(KeyCode::Backspace),
        "\x7f" => return Some(KeyCode::Delete),
        _ => {}
    }

    let special = [
        (Key::Escape, KeyCode::Esc),
        (Key::Return, KeyCode::Enter),
        (Key::Backspace, KeyCode::Backspace),
        (Key::UpArrow, KeyCode::Up),
        (Key::DownArrow, KeyCode::Down),
        (Key::LeftArrow, KeyCode::Left),
        (Key::RightArrow, KeyCode::Right),
        (Key::Home, KeyCode::Home),
        (Key::End, KeyCode::End),
        (Key::Delete, KeyCode::Delete),
        (Key::Insert, KeyCode::Insert),
        (Key::PageUp, KeyCode::PageUp),
        (Key::PageDown, KeyCode::PageDown),
        (Key::F1, KeyCode::F(1)),
        (Key::F2, KeyCode::F(2)),
        (Key::F3, KeyCode::F(3)),
        (Key::F4, KeyCode::F(4)),
        (Key::F5, KeyCode::F(5)),
        (Key::F6, KeyCode::F(6)),
        (Key::F7, KeyCode::F(7)),
        (Key::F8, KeyCode::F(8)),
        (Key::F9, KeyCode::F(9)),
        (Key::F10, KeyCode::F(10)),
        (Key::F11, KeyCode::F(11)),
        (Key::F12, KeyCode::F(12)),
    ];

    if key_is(text, Key::Tab) {
        return Some(if shift {
            KeyCode::BackTab
        } else {
            KeyCode::Tab
        });
    }
    if key_is(text, Key::Backtab) {
        return Some(KeyCode::BackTab);
    }
    for (key, code) in special {
        if key_is(text, key) {
            return Some(code);
        }
    }

    let mut chars = text.chars();
    let ch = chars.next()?;
    (chars.next().is_none() && !ch.is_control()).then_some(KeyCode::Char(ch))
}

fn file_icon(entry: &Entry) -> (char, &'static str) {
    if entry.directory {
        return (ICON_FOLDER, "38;5;109");
    }
    let name = entry.name.to_ascii_lowercase();
    let extension = entry
        .path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if name == "cargo.toml" || name == "cargo.lock" {
        return (ICON_RUST, "38;5;208");
    }
    if name.ends_with(".lock") || name.contains("artifact-lock") || name.contains("build-lock") {
        return (ICON_LOCK, "38;5;244");
    }
    match extension.as_str() {
        "" | "txt" | "text" | "md" | "markdown" | "rst" | "log" => (ICON_DOCUMENT, "38;5;255"),
        "pdf" => (ICON_PDF, "38;5;203"),
        "doc" | "docx" | "odt" | "rtf" | "xls" | "xlsx" | "ods" | "csv" | "ppt" | "pptx"
        | "odp" => (ICON_OFFICE, "38;5;75"),
        "rs" => (ICON_RUST, "38;5;208"),
        "c" | "h" | "cpp" | "hpp" | "cs" | "go" | "py" | "js" | "ts" | "tsx" | "jsx" | "html"
        | "css" | "scss" | "toml" | "yaml" | "yml" | "json" | "xml" | "sh" | "bash" | "ps1"
        | "bat" | "cmd" => (ICON_CODE, "38;5;114"),
        "exe" | "com" | "msi" => (ICON_EXECUTABLE, "38;5;75"),
        "dll" => (ICON_COMPONENT, "38;5;110"),
        "pdb" | "obj" | "lib" | "a" => (ICON_BUILD, "38;5;244"),
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "svg" | "ico" => (ICON_IMAGE, "38;5;176"),
        "mp3" | "wav" | "flac" | "ogg" | "m4a" => (ICON_AUDIO, "38;5;175"),
        "mp4" | "mkv" | "avi" | "mov" | "webm" => (ICON_VIDEO, "38;5;175"),
        "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "bz2" => (ICON_ARCHIVE, "38;5;179"),
        _ => (ICON_DOCUMENT, "38;5;250"),
    }
}

fn framed_left(content: &str, width: usize, border_color: &str) -> String {
    let visible = visible_width(content);
    let padding = width.saturating_sub(visible + 2);
    format!(
        "\x1b[{border_color}m│\x1b[0m {content}{} \x1b[{border_color}m│\x1b[0m",
        " ".repeat(padding)
    )
}

fn framed_center(content: &str, width: usize, border_color: &str) -> String {
    let visible = visible_width(content);
    let free = width.saturating_sub(visible);
    let left = free / 2;
    let right = free.saturating_sub(left);
    format!(
        "\x1b[{border_color}m│\x1b[0m{}{}{}\x1b[{border_color}m│\x1b[0m",
        " ".repeat(left),
        content,
        " ".repeat(right)
    )
}

fn visible_width(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut visible = 0;
    while index < bytes.len() {
        if bytes[index] == 0x1b && index + 1 < bytes.len() && bytes[index + 1] == b'[' {
            index += 2;
            while index < bytes.len() {
                let byte = bytes[index];
                index += 1;
                if (0x40..=0x7e).contains(&byte) {
                    break;
                }
            }
            continue;
        }
        if let Some(ch) = text[index..].chars().next() {
            visible += 1;
            index += ch.len_utf8();
        } else {
            break;
        }
    }
    visible
}

fn centered_frame_line(content: &str, terminal_width: usize, frame_width: usize) -> String {
    let inner_width = frame_width.saturating_sub(2);
    let margin = " ".repeat(terminal_width.saturating_sub(frame_width) / 2);
    format!(
        "{margin}{}",
        framed_center(content, inner_width, "38;5;244")
    )
}

fn push_last_line(out: &mut String, line: &str) {
    out.push_str(line);
}
fn push_line(out: &mut String, line: &str) {
    out.push_str(line);
    out.push_str("\r\n");
}

fn truncate(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut chars = text.chars();
    let taken = chars.by_ref().take(max).collect::<String>();
    if chars.next().is_some() && max > 1 {
        let mut shortened = taken.chars().take(max - 1).collect::<String>();
        shortened.push('…');
        shortened
    } else {
        taken
    }
}

fn palette_color(color: crate::format::PaletteColor) -> Rgb {
    match color {
        crate::format::PaletteColor::White => Rgb(0xEB, 0xDB, 0xB2),
        crate::format::PaletteColor::Red => Rgb(0xFB, 0x49, 0x34),
        crate::format::PaletteColor::Orange => Rgb(0xFE, 0x80, 0x19),
        crate::format::PaletteColor::Yellow => Rgb(0xFA, 0xBD, 0x2F),
        crate::format::PaletteColor::Green => Rgb(0xB8, 0xBB, 0x26),
        crate::format::PaletteColor::Cyan => Rgb(0x8E, 0xC0, 0x7C),
        crate::format::PaletteColor::Blue => Rgb(0x83, 0xA5, 0x98),
        crate::format::PaletteColor::Purple => Rgb(0xD3, 0x86, 0x9B),
        crate::format::PaletteColor::Gray => Rgb(0x92, 0x83, 0x74),
    }
}

fn prose_wrap_rows(line: &str, width: usize) -> usize {
    if line.is_empty() {
        return 1;
    }
    let width = width.max(1);
    let mut rows = 1usize;
    let mut used = 0usize;
    for word in line.split_whitespace() {
        let mut len = word.chars().count();
        if used == 0 {
            while len > width {
                rows += 1;
                len -= width;
            }
            used = len;
        } else if used + 1 + len <= width {
            used += 1 + len;
        } else {
            rows += 1;
            while len > width {
                rows += 1;
                len -= width;
            }
            used = len;
        }
    }
    rows
}

fn visual_line_numbers(
    screen: &vt100::Screen,
    document: &document::HsstDocument,
) -> (u16, Vec<(u16, usize)>) {
    let mut lines = Vec::new();
    for raw in document.body.split_inclusive('\n') {
        let no_lf = raw.strip_suffix('\n').unwrap_or(raw);
        lines.push(no_lf.strip_suffix('\r').unwrap_or(no_lf));
    }
    if document.body.ends_with('\n') {
        lines.push("");
    }
    if lines.is_empty() {
        lines.push("");
    }

    let (rows, cols) = screen.size();
    let mut gutter = 5u16;
    for row in 0..rows {
        if screen_line_number(screen, row, lines.len()).is_some() {
            let mut last_digit = None;
            for col in 0..cols.min(12) {
                if let Some(cell) = screen.cell(row, col) {
                    let content = cell.contents();
                    if content.chars().any(|ch| ch.is_ascii_digit()) {
                        last_digit = Some(col);
                    } else if last_digit.is_some() && !content.trim().is_empty() {
                        break;
                    }
                }
            }
            if let Some(last) = last_digit {
                gutter = (last + 2).max(4);
                break;
            }
        }
    }

    let text_width = cols.saturating_sub(gutter).max(1) as usize;
    let mut base = vec![1usize; lines.len()];
    let mut next = 1usize;
    for (index, line) in lines.iter().enumerate() {
        base[index] = next;
        next += prose_wrap_rows(line, text_width);
    }

    let mut out = Vec::new();
    let mut next_visible = None::<usize>;
    for row in 0..rows {
        if let Some(line_index) = screen_line_number(screen, row, lines.len()) {
            let number = base[line_index];
            out.push((row, number));
            next_visible = Some(number + 1);
            continue;
        }

        let Some(number) = next_visible else {
            continue;
        };

        let mut has_text = false;
        let mut is_editor_filler = false;
        for col in gutter..cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let content = cell.contents();
            if !content.trim().is_empty() {
                if content.trim() == "~" {
                    is_editor_filler = true;
                }
                has_text = true;
                break;
            }
        }
        if is_editor_filler {
            next_visible = None;
            continue;
        }
        if has_text {
            out.push((row, number));
            next_visible = Some(number + 1);
        }
    }

    (gutter, out)
}

fn screen_line_number(screen: &vt100::Screen, row: u16, line_count: usize) -> Option<usize> {
    let (_, cols) = screen.size();
    let mut text = String::new();
    for col in 0..cols.min(10) {
        let Some(cell) = screen.cell(row, col) else {
            continue;
        };
        if !cell.is_wide_continuation() {
            text.push_str(cell.contents());
        }
    }

    let mut last = None;
    let mut digits = String::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if !digits.is_empty() {
            if let Ok(number) = digits.parse::<usize>()
                && (1..=line_count).contains(&number)
            {
                last = Some(number - 1);
            }
            digits.clear();
        }
    }
    last
}

type ScreenCellMatch = (u16, usize, usize);
type ScreenRowMatch = (u16, Vec<ScreenCellMatch>);

fn match_source_row(screen: &vt100::Screen, row: u16, source: &str) -> Option<ScreenRowMatch> {
    if source.is_empty() {
        return None;
    }
    let (_, cols) = screen.size();
    let mut best: Option<ScreenRowMatch> = None;

    for start_col in 0..cols {
        let mut col = start_col;
        let mut matched = Vec::new();
        for (byte, ch) in source.char_indices() {
            while col < cols
                && screen
                    .cell(row, col)
                    .is_some_and(|cell| cell.is_wide_continuation())
            {
                col += 1;
            }
            if col >= cols {
                break;
            }
            let Some(cell) = screen.cell(row, col) else {
                break;
            };
            let contents = cell.contents();
            let mut chars = contents.chars();
            if chars.next() != Some(ch) || chars.next().is_some() {
                break;
            }
            let end = byte + ch.len_utf8();
            matched.push((col, byte, end));
            col += if cell.is_wide() { 2 } else { 1 };
        }
        if matched.len() > best.as_ref().map_or(0, |(_, cells)| cells.len()) {
            best = Some((start_col, matched));
        }
    }
    best.filter(|(_, cells)| !cells.is_empty())
}

fn native_format_overlay(
    screen: &vt100::Screen,
    document: &document::HsstDocument,
) -> HashMap<(u16, u16), crate::format::TextStyle> {
    let runs = document::formatting_runs(document);
    if runs.is_empty() || document.body.is_empty() {
        return HashMap::new();
    }

    let mut lines = Vec::new();
    let mut absolute = 0usize;
    for raw in document.body.split_inclusive('\n') {
        let no_lf = raw.strip_suffix('\n').unwrap_or(raw);
        let line = no_lf.strip_suffix('\r').unwrap_or(no_lf);
        lines.push((absolute, line));
        absolute += raw.len();
    }
    if document.body.ends_with('\n') {
        lines.push((document.body.len(), ""));
    }
    if lines.is_empty() {
        lines.push((0, document.body.as_str()));
    }

    let (rows, _) = screen.size();
    let mut overlay = HashMap::new();
    let mut active_line = None::<usize>;
    let mut consumed = 0usize;

    for row in 0..rows {
        if let Some(line) = screen_line_number(screen, row, lines.len()) {
            active_line = Some(line);
            consumed = 0;
        }
        let Some(line_index) = active_line else {
            continue;
        };
        let Some((line_start, line)) = lines.get(line_index).copied() else {
            continue;
        };
        if consumed >= line.len() || !line.is_char_boundary(consumed) {
            continue;
        }
        let remaining = &line[consumed..];
        let Some((_, matched)) = match_source_row(screen, row, remaining) else {
            continue;
        };

        let mut new_consumed = consumed;
        for (col, local_start, local_end) in matched {
            let offset = line_start + consumed + local_start;
            let mut style = crate::format::TextStyle::default();
            for (start, end, run_style) in &runs {
                if *start <= offset && offset < *end {
                    style.bold |= run_style.bold;
                    style.italic |= run_style.italic;
                    style.underline |= run_style.underline;
                    style.strikethrough |= run_style.strikethrough;
                    if run_style.foreground.is_some() {
                        style.foreground = run_style.foreground;
                    }
                    if run_style.background.is_some() {
                        style.background = run_style.background;
                    }
                }
            }
            if style != crate::format::TextStyle::default() {
                overlay.insert((row, col), style);
            }
            new_consumed = consumed + local_end;
        }
        consumed = new_consumed;
    }
    overlay
}

fn native_alignment_offsets(
    screen: &vt100::Screen,
    document: &document::HsstDocument,
) -> HashMap<(u16, u16), f32> {
    let alignments = document::paragraph_alignments(document);
    if alignments.is_empty() || document.body.is_empty() {
        return HashMap::new();
    }
    let mut lines = Vec::new();
    let mut absolute = 0usize;
    for raw in document.body.split_inclusive('\n') {
        let no_lf = raw.strip_suffix('\n').unwrap_or(raw);
        let line = no_lf.strip_suffix('\r').unwrap_or(no_lf);
        lines.push((absolute, line));
        absolute += raw.len();
    }
    if document.body.ends_with('\n') {
        lines.push((document.body.len(), ""));
    }
    let (rows, cols) = screen.size();
    let mut offsets = HashMap::new();
    let mut active_line = None::<usize>;
    let mut consumed = 0usize;
    for row in 0..rows {
        if let Some(line) = screen_line_number(screen, row, lines.len()) {
            active_line = Some(line);
            consumed = 0;
        }
        let Some(line_index) = active_line else {
            continue;
        };
        let Some((line_start, line)) = lines.get(line_index).copied() else {
            continue;
        };
        if consumed >= line.len() || !line.is_char_boundary(consumed) {
            continue;
        }
        let line_end = line_start + line.len();
        let alignment = alignments
            .iter()
            .find(|(start, end, _)| *start <= line_start && line_end <= *end)
            .or_else(|| {
                alignments
                    .iter()
                    .find(|(start, end, _)| *start <= line_start && line_start <= *end)
            })
            .map(|(_, _, alignment)| *alignment)
            .unwrap_or_default();
        if alignment == crate::format::ParagraphAlignment::Left {
            continue;
        }
        let remaining = &line[consumed..];
        let Some((_, matched)) = match_source_row(screen, row, remaining) else {
            continue;
        };
        if matched.is_empty() {
            continue;
        }
        let right_edge = matched
            .iter()
            .map(|(col, _, _)| *col as usize + 1)
            .max()
            .unwrap_or(0);
        let spare = (cols as usize).saturating_sub(right_edge + 1);
        match alignment {
            crate::format::ParagraphAlignment::Left => {}
            crate::format::ParagraphAlignment::Center
            | crate::format::ParagraphAlignment::Right => {
                let shift = if alignment == crate::format::ParagraphAlignment::Center {
                    spare as f32 / 2.0
                } else {
                    spare as f32
                };
                for (col, _, _) in &matched {
                    offsets.insert((row, *col), shift);
                }
            }
            crate::format::ParagraphAlignment::Justify => {
                let spaces = matched
                    .iter()
                    .filter(|(_, local_start, local_end)| {
                        remaining[*local_start..*local_end]
                            .chars()
                            .all(char::is_whitespace)
                    })
                    .count();
                if spaces > 0
                    && spare > 0
                    && consumed + matched.last().map(|(_, _, end)| *end).unwrap_or(0) < line.len()
                {
                    let mut seen = 0usize;
                    for (col, local_start, local_end) in &matched {
                        offsets.insert((row, *col), spare as f32 * seen as f32 / spaces as f32);
                        if remaining[*local_start..*local_end]
                            .chars()
                            .all(char::is_whitespace)
                        {
                            seen += 1;
                        }
                    }
                }
            }
        }
        if let Some((_, _, last_end)) = matched.last() {
            consumed += *last_end;
        }
    }
    offsets
}

fn terminal_color(value: vt100::Color, default: Rgb) -> Rgb {
    const COLORS: [Rgb; 16] = [
        Rgb(0x11, 0x16, 0x19),
        Rgb(0xF2, 0x6B, 0x6B),
        Rgb(0xA3, 0xC7, 0x86),
        Rgb(0xE8, 0xCC, 0x83),
        Rgb(0x82, 0xAD, 0xE0),
        Rgb(0xC9, 0x9F, 0xCE),
        Rgb(0xC0, 0xCD, 0xD7),
        Rgb(0xDF, 0xE8, 0xEF),
        Rgb(0x67, 0x6E, 0x75),
        Rgb(0xFF, 0x87, 0x87),
        Rgb(0xC4, 0xEB, 0xA8),
        Rgb(0xFF, 0xE8, 0xA6),
        Rgb(0xA8, 0xD1, 0xFF),
        Rgb(0xEB, 0xC1, 0xF0),
        Rgb(0xE2, 0xEF, 0xF9),
        Rgb(0xFF, 0xFF, 0xFF),
    ];
    match value {
        vt100::Color::Default => default,
        vt100::Color::Rgb(r, g, b) => Rgb(r, g, b),
        vt100::Color::Idx(i) if i < 16 => COLORS[i as usize],
        vt100::Color::Idx(i) if i >= 232 => {
            let v = 8 + (i - 232) * 10;
            Rgb(v, v, v)
        }
        vt100::Color::Idx(i) => {
            let i = i - 16;
            let component = |n| if n == 0 { 0 } else { 55 + n * 40 };
            Rgb(component(i / 36), component(i / 6 % 6), component(i % 6))
        }
    }
}

#[derive(Clone, Copy)]
enum TerminalIcon {
    Folder,
    Document,
    Code,
    Executable,
    Component,
    Build,
    Image,
    Audio,
    Video,
    Archive,
    Pdf,
    Office,
    Lock,
    Rust,
}

fn terminal_icon(ch: char) -> Option<TerminalIcon> {
    Some(match ch {
        ICON_FOLDER => TerminalIcon::Folder,
        ICON_DOCUMENT => TerminalIcon::Document,
        ICON_CODE => TerminalIcon::Code,
        ICON_EXECUTABLE => TerminalIcon::Executable,
        ICON_COMPONENT => TerminalIcon::Component,
        ICON_BUILD => TerminalIcon::Build,
        ICON_IMAGE => TerminalIcon::Image,
        ICON_AUDIO => TerminalIcon::Audio,
        ICON_VIDEO => TerminalIcon::Video,
        ICON_ARCHIVE => TerminalIcon::Archive,
        ICON_PDF => TerminalIcon::Pdf,
        ICON_OFFICE => TerminalIcon::Office,
        ICON_LOCK => TerminalIcon::Lock,
        ICON_RUST => TerminalIcon::Rust,
        _ => return None,
    })
}

fn icon_shade(color: Rgb, numerator: u16, denominator: u16) -> Rgb {
    let scale = |component: u8| ((u16::from(component) * numerator / denominator).min(255)) as u8;
    Rgb(scale(color.0), scale(color.1), scale(color.2))
}
fn icon_bright(color: Rgb) -> Rgb {
    let lift = |component: u8| component.saturating_add(48);
    Rgb(lift(color.0), lift(color.1), lift(color.2))
}

struct IconCanvas<'a> {
    pixels: &'a mut [Rgba8Pixel],
    surface: (u32, u32),
    origin: (i32, i32),
    size: (i32, i32),
}

impl IconCanvas<'_> {
    fn rect(&mut self, grid: (i32, i32, i32, i32), color: Rgb) {
        let (gx, gy, gw, gh) = grid;
        let (origin_x, origin_y) = self.origin;
        let (icon_width, icon_height) = self.size;
        let x0 = origin_x + gx * icon_width / 16;
        let y0 = origin_y + gy * icon_height / 16;
        let x1 = origin_x + (gx + gw) * icon_width / 16;
        let y1 = origin_y + (gy + gh) * icon_height / 16;
        fill_rect(
            self.pixels,
            self.surface,
            (x0, y0, (x1 - x0).max(1), (y1 - y0).max(1)),
            color,
        );
    }
}

fn draw_terminal_icon(
    pixels: &mut [Rgba8Pixel],
    surface: (u32, u32),
    origin: (i32, i32),
    cell_size: (f32, f32),
    icon: TerminalIcon,
    color: Rgb,
) {
    let (cell_width, cell_height) = cell_size;
    let iw = (cell_width * 2.0).round().max(12.0) as i32;
    let ih = cell_height.round().max(14.0) as i32;
    let mut canvas = IconCanvas {
        pixels,
        surface,
        origin,
        size: (iw, ih),
    };
    let dark = icon_shade(color, 2, 5);
    let mid = icon_shade(color, 3, 4);
    let bright = icon_bright(color);

    match icon {
        TerminalIcon::Folder => {
            canvas.rect((2, 3, 6, 2), bright);
            canvas.rect((1, 5, 14, 9), color);
            canvas.rect((2, 6, 12, 7), dark);
            canvas.rect((3, 8, 9, 1), bright);
            canvas.rect((11, 11, 2, 2), mid);
        }
        TerminalIcon::Document | TerminalIcon::Pdf | TerminalIcon::Office => {
            canvas.rect((3, 1, 10, 14), color);
            canvas.rect((4, 2, 8, 12), dark);
            canvas.rect((10, 1, 3, 3), bright);
            canvas.rect((5, 6, 6, 1), bright);
            canvas.rect((5, 9, 5, 1), mid);
            canvas.rect((5, 12, 4, 1), mid);
            if matches!(icon, TerminalIcon::Pdf) {
                canvas.rect((4, 13, 8, 1), bright);
            } else if matches!(icon, TerminalIcon::Office) {
                canvas.rect((8, 5, 1, 8), bright);
            }
        }
        TerminalIcon::Code => {
            canvas.rect((1, 2, 14, 12), color);
            canvas.rect((2, 3, 12, 10), dark);
            canvas.rect((4, 6, 2, 1), bright);
            canvas.rect((5, 7, 2, 1), bright);
            canvas.rect((4, 8, 2, 1), bright);
            canvas.rect((9, 9, 3, 1), mid);
        }
        TerminalIcon::Executable => {
            canvas.rect((4, 2, 8, 12), color);
            canvas.rect((2, 5, 12, 6), color);
            canvas.rect((5, 4, 6, 8), dark);
            canvas.rect((6, 6, 4, 4), bright);
            canvas.rect((7, 7, 2, 2), mid);
        }
        TerminalIcon::Component => {
            canvas.rect((3, 4, 10, 8), color);
            canvas.rect((4, 5, 8, 6), dark);
            for pin_y in [5, 8, 11] {
                canvas.rect((1, pin_y, 2, 1), bright);
                canvas.rect((13, pin_y, 2, 1), bright);
            }
            canvas.rect((6, 7, 4, 2), mid);
        }
        TerminalIcon::Build => {
            canvas.rect((4, 3, 8, 2), bright);
            canvas.rect((2, 5, 12, 8), color);
            canvas.rect((3, 6, 10, 6), dark);
            canvas.rect((7, 5, 2, 8), mid);
            canvas.rect((3, 8, 10, 1), bright);
        }
        TerminalIcon::Image => {
            canvas.rect((1, 2, 14, 12), color);
            canvas.rect((2, 3, 12, 10), dark);
            canvas.rect((10, 5, 2, 2), bright);
            canvas.rect((3, 10, 10, 1), mid);
            canvas.rect((4, 9, 3, 1), bright);
            canvas.rect((7, 8, 3, 2), color);
        }
        TerminalIcon::Audio => {
            canvas.rect((1, 3, 14, 10), dark);
            for (gx, gy, gh) in [(3, 7, 3), (5, 5, 6), (7, 3, 10), (9, 5, 6), (11, 7, 3)] {
                canvas.rect((gx, gy, 1, gh), bright);
            }
        }
        TerminalIcon::Video => {
            canvas.rect((1, 2, 14, 11), color);
            canvas.rect((2, 3, 12, 9), dark);
            canvas.rect((6, 5, 2, 6), bright);
            canvas.rect((8, 6, 2, 4), bright);
            canvas.rect((10, 7, 1, 2), bright);
            canvas.rect((5, 14, 6, 1), mid);
        }
        TerminalIcon::Archive => {
            for gy in [3, 7, 11] {
                canvas.rect((2, gy, 12, 3), color);
                canvas.rect((3, gy + 1, 8, 1), dark);
                canvas.rect((12, gy + 1, 1, 1), bright);
            }
        }
        TerminalIcon::Lock => {
            canvas.rect((5, 2, 6, 2), color);
            canvas.rect((4, 4, 2, 4), color);
            canvas.rect((10, 4, 2, 4), color);
            canvas.rect((3, 7, 10, 7), color);
            canvas.rect((4, 8, 8, 5), dark);
            canvas.rect((7, 9, 2, 3), bright);
        }
        TerminalIcon::Rust => {
            canvas.rect((6, 1, 4, 2), color);
            canvas.rect((6, 13, 4, 2), color);
            canvas.rect((1, 6, 2, 4), color);
            canvas.rect((13, 6, 2, 4), color);
            canvas.rect((3, 3, 10, 10), color);
            canvas.rect((4, 4, 8, 8), dark);
            canvas.rect((6, 6, 4, 4), bright);
            canvas.rect((7, 7, 2, 2), mid);
        }
    }
}

fn fill_rect(
    pixels: &mut [Rgba8Pixel],
    surface: (u32, u32),
    rect: (i32, i32, i32, i32),
    color: Rgb,
) {
    let (width, height) = surface;
    let (x, y, w, h) = rect;
    let left = x.max(0) as u32;
    let top = y.max(0) as u32;
    let right = (x + w).max(0).min(width as i32) as u32;
    let bottom = (y + h).max(0).min(height as i32) as u32;
    for py in top..bottom {
        let start = (py * width + left) as usize;
        let end = (py * width + right) as usize;
        for pixel in &mut pixels[start..end] {
            *pixel = Rgba8Pixel {
                r: color.0,
                g: color.1,
                b: color.2,
                a: 255,
            };
        }
    }
}

fn draw_glyph(
    pixels: &mut [Rgba8Pixel],
    surface: (u32, u32),
    cell_x: i32,
    baseline: i32,
    glyph: &Glyph,
    color: Rgb,
    italic: bool,
) {
    let (width, height) = surface;
    if glyph.metrics.width == 0 || glyph.metrics.height == 0 {
        return;
    }
    let start_x = cell_x + glyph.metrics.xmin;
    let start_y = baseline - glyph.metrics.ymin - glyph.metrics.height as i32;

    for gy in 0..glyph.metrics.height {
        let shear = if italic {
            ((glyph.metrics.height.saturating_sub(1 + gy)) as f32 * 0.18).round() as i32
        } else {
            0
        };
        for gx in 0..glyph.metrics.width {
            let x = start_x + gx as i32 + shear;
            let y = start_y + gy as i32;
            if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
                continue;
            }
            let alpha = glyph.alpha[gy * glyph.metrics.width + gx] as u16;
            if alpha == 0 {
                continue;
            }
            let index = y as usize * width as usize + x as usize;
            let dst = pixels[index];
            let inv = 255u16 - alpha;
            let sr = color.0 as u16 * alpha / 255;
            let sg = color.1 as u16 * alpha / 255;
            let sb = color.2 as u16 * alpha / 255;
            pixels[index] = Rgba8Pixel {
                r: (sr + dst.r as u16 * inv / 255).min(255) as u8,
                g: (sg + dst.g as u16 * inv / 255).min(255) as u8,
                b: (sb + dst.b as u16 * inv / 255).min(255) as u8,
                a: 255,
            };
        }
    }
}

#[cfg(test)]
mod app_input_tests {
    use super::*;

    #[test]
    fn bridged_editor_shortcut_maps_windows_editing_keys() {
        let ctrl = KeyModifiers::CONTROL;
        assert_eq!(
            bridged_editor_shortcut(KeyEvent::new(KeyCode::Left, ctrl)),
            Some(KeyCode::F(13))
        );
        assert_eq!(
            bridged_editor_shortcut(KeyEvent::new(KeyCode::Right, ctrl)),
            Some(KeyCode::F(14))
        );
        assert_eq!(
            bridged_editor_shortcut(KeyEvent::new(KeyCode::Backspace, ctrl)),
            Some(KeyCode::F(15))
        );
        assert_eq!(
            bridged_editor_shortcut(KeyEvent::new(KeyCode::Delete, ctrl)),
            Some(KeyCode::F(16))
        );
        assert_eq!(
            bridged_editor_shortcut(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            None
        );
        assert_eq!(
            bridged_editor_shortcut(KeyEvent::new(KeyCode::Char('z'), ctrl)),
            Some(KeyCode::F(17))
        );
        assert_eq!(
            bridged_editor_shortcut(KeyEvent::new(KeyCode::Char('y'), ctrl)),
            Some(KeyCode::F(18))
        );
        assert_eq!(
            bridged_editor_shortcut(KeyEvent::new(KeyCode::Char('a'), ctrl)),
            Some(KeyCode::F(19))
        );
        assert_eq!(
            bridged_editor_shortcut(KeyEvent::new(KeyCode::Char('c'), ctrl)),
            Some(KeyCode::F(23))
        );
        assert_eq!(
            bridged_editor_shortcut(KeyEvent::new(KeyCode::Char('x'), ctrl)),
            Some(KeyCode::F(24))
        );
        assert_eq!(
            bridged_editor_shortcut(KeyEvent::new(
                KeyCode::Char('Z'),
                ctrl | KeyModifiers::SHIFT
            )),
            Some(KeyCode::F(18))
        );
        assert_eq!(raw_key_code("\x08", false), Some(KeyCode::Backspace));
        assert_eq!(raw_key_code("\x7f", false), Some(KeyCode::Delete));
        assert_eq!(
            status_line_number("NORMAL  Capítulo 1.hsst      12:4 utf-8 prose"),
            Some(12)
        );
    }
}
