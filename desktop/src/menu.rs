//! One menu and shortcut map for the ordinary and visual-test windows.
use gpui::{App, KeyBinding, Menu, MenuItem, OsAction, actions};
use gpui_component::input;

actions!(
    deck,
    [
        Quit,
        Hide,
        HideOthers,
        ShowAll,
        CloseWindow,
        Minimize,
        Zoom,
        FullScreen,
        NewChat,
        Find,
        FindFile,
        ToggleFiles,
        ToggleChanges,
        ToggleFleet,
        Compact,
        Wide,
        ResetSizes,
        Next,
        Previous,
        FocusComposer,
        Reload
    ]
);

pub fn init(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.bind_keys([
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("ctrl-cmd-f", FullScreen, None),
        KeyBinding::new("cmd-n", NewChat, None),
        KeyBinding::new("cmd-k", Find, None),
        KeyBinding::new("cmd-p", FindFile, None),
        KeyBinding::new("cmd-1", Compact, None),
        KeyBinding::new("cmd-2", Wide, None),
        KeyBinding::new("cmd-3", ToggleFiles, None),
        KeyBinding::new("cmd-shift-g", ToggleChanges, None),
        KeyBinding::new("cmd-b", ToggleFleet, None),
        KeyBinding::new("alt-cmd-up", Previous, None),
        KeyBinding::new("alt-cmd-down", Next, None),
        KeyBinding::new("cmd-l", FocusComposer, None),
        KeyBinding::new("cmd-r", Reload, None),
    ]);

    cx.set_menus([
        Menu::new("Cyberdeck").items([
            MenuItem::action("Hide Cyberdeck", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Cyberdeck", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Conversation", NewChat),
            MenuItem::action("Close Window", CloseWindow),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", input::Undo, OsAction::Undo),
            MenuItem::os_action("Redo", input::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", input::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", input::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", input::Paste, OsAction::Paste),
            MenuItem::os_action("Select All", input::SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Compact Fleet", Compact),
            MenuItem::action("Wide Fleet", Wide),
            MenuItem::action("Toggle Fleet", ToggleFleet),
            MenuItem::action("Toggle Workspace", ToggleFiles),
            MenuItem::action("Toggle Local Changes", ToggleChanges),
            MenuItem::action("Reset Pane Sizes", ResetSizes),
            MenuItem::separator(),
            MenuItem::action("Reload Conversation", Reload),
            MenuItem::action("Toggle Full Screen", FullScreen),
        ]),
        Menu::new("Go").items([
            MenuItem::action("Search Fleet", Find),
            MenuItem::action("Filter Visible Files", FindFile),
            MenuItem::action("Focus Composer", FocusComposer),
            MenuItem::separator(),
            MenuItem::action("Previous Session", Previous),
            MenuItem::action("Next Session", Next),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", Zoom),
        ]),
    ]);
}
