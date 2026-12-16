use std::borrow::Cow;
use std::fs::File;
use std::path::PathBuf;

use ai::workspace::WorkspaceMetadata;
use csv::Writer;
use enclose::enclose;
use itertools::Itertools;
use settings::Setting as _;
use settings::manager::SettingsManager;
use warp_core::context_flag::ContextFlag;
use warp_errors::{report_error, report_if_error};
use warp_util::path::user_friendly_path;
use warpui::actions::StandardAction;
use warpui::keymap::{Keystroke, Trigger};
use warpui::platform::menu::{
    CustomMenuItem, Menu, MenuBar, MenuItem, MenuItemProperties, MenuItemPropertyChanges,
};
use warpui::windowing::WindowManager;
use warpui::{AppContext, SingletonEntity};

use crate::ai::persisted_workspace::PersistedWorkspace;
use crate::auth;
use crate::auth::AuthStateProvider;
use crate::default_terminal::DefaultTerminal;
use crate::features::{FeatureFlag, runtime_flags_menu_items};
use crate::root_view::OpenLaunchConfigArg;
use crate::server::telemetry::LaunchConfigUiLocation;
use crate::settings::{
    AISettings, BlockVisibilitySettings, DebugSettings, DefaultSessionMode, SelectionSettings,
};
use crate::terminal::alt_screen_reporting::AltScreenReporting;
use crate::terminal::session_settings::SessionSettings;
use crate::terminal::settings::{SpacingMode, TerminalSettings};
use crate::undo_close::UndoCloseStack;
use crate::user_config::WarpConfig;
use crate::util::bindings::{self, CustomAction, trigger_to_keystroke};
use crate::util::links;
use crate::workspace::sync_inputs::SyncedInputState;
use crate::workspace::WorkspaceAction;

type CheckmarkStatusGetter = dyn 'static + Fn(&mut AppContext) -> bool;

const ENABLE_SHELL_DEBUG_MODE_MENU_ITEM_NAME: &str =
    "Enable Shell Debug Mode (-x) for New Sessions";
const DISABLE_SHELL_DEBUG_MODE_MENU_ITEM_NAME: &str =
    "Disable Shell Debug Mode (-x) for New Sessions";
const ENABLE_IN_BAND_GENERATORS_MENU_ITEM_NAME: &str = "Enable In-band Generators for New Sessions";
const DISABLE_IN_BAND_GENERATORS_MENU_ITEM_NAME: &str =
    "Disable in-band generators for new sessions";
const ENABLE_PTY_RECORDING: &str = "Enable PTY Recording Mode (warp.pty.recording)";
const DISABLE_PTY_RECORDING: &str = "Disable PTY Recording Mode (warp.pty.recording)";
const SHOW_BOOTSTRAP_BLOCK_MENU_ITEM_NAME: &str = "Show Initialization Block";
const HIDE_BOOTSTRAP_BLOCK_MENU_ITEM_NAME: &str = "Hide Initialization Block";
const SHOW_IN_BAND_COMMAND_BLOCKS_MENU_ITEM_NAME: &str = "Show In-band Command Blocks";
const HIDE_IN_BAND_COMMAND_BLOCKS_MENU_ITEM_NAME: &str = "Hide In-band Command Blocks";
const SHOW_SSH_COMMAND_BLOCKS_MENU_ITEM_NAME: &str = "Show Warpified SSH Blocks";
const HIDE_SSH_COMMAND_BLOCKS_MENU_ITEM_NAME: &str = "Hide Warpified SSH Blocks";
const EXPORT_DEFAULT_SETTINGS_CSV_MENU_ITEM_NAME: &str =
    "Export Default Settings as CSV to home dir";

const SETTINGS_CSV_FILE_NAME: &str = "warp_default_settings.csv";
const MAX_RECENT_REPOS_IN_MENU: usize = 10;

/// Creates the root app menu bar
pub fn menu_bar(ctx: &mut AppContext) -> MenuBar {
    if crate::swarm::SWARM_CHROME {
        return MenuBar::new(vec![
            make_new_app_menu(ctx),
            make_new_file_menu(ctx),
            make_new_edit_menu(ctx),
            make_new_view_menu(ctx),
            make_new_tab_menu(ctx),
            make_new_blocks_menu(ctx),
            make_new_window_menu(),
            make_new_help_menu(),
        ]);
    }
    MenuBar::new(vec![
        make_new_app_menu(ctx),
        make_new_file_menu(ctx),
        make_new_edit_menu(ctx),
        make_new_view_menu(ctx),
        make_new_tab_menu(ctx),
        make_new_blocks_menu(ctx),
        make_new_ai_menu(ctx),
        make_new_drive_menu(ctx),
        make_new_window_menu(),
        make_new_help_menu(),
    ])
}

// Creates the app dock menu
// Menu here instead of MenuBar, since we only need one vec<MenuItem> in the dock
// To create submenus, we could use MenuItem::Custom(CustomMenuItem::new_with_submenu(...))
pub fn dock_menu(ctx: &AppContext) -> Menu {
    let new_window = MenuItem::Custom(CustomMenuItem::new(
        "New Window",
        move |ctx| {
            ctx.dispatch_global_action("root_view:open_new", &());
            ctx.dispatch_global_action("workspace:save_app", &());
        },
        no_updates,
        Some(Keystroke::parse("cmd-n").expect("Valid keystroke")),
    ));
    if !crate::swarm::SWARM_CHROME {
        return Menu::new("New Window", vec![new_window]);
    }
    // swarm-term: what needs attention (sessions that failed, connections
    // that were lost), then New Session. Rebuilt each time the Dock shows it.
    let mut items = Vec::new();
    #[cfg(unix)]
    for (tab, what) in crate::swarm::sessions::SwarmSessions::as_ref(ctx).needing_attention() {
        items.push(MenuItem::Custom(CustomMenuItem::new(
            &what,
            move |ctx| ctx.dispatch_global_action("root_view:swarm_open_session", &tab),
            no_updates,
            None,
        )));
    }
    #[cfg(not(unix))]
    let _ = ctx;
    if !items.is_empty() {
        items.push(MenuItem::Separator);
    }
    let new_session = Some(WorkspaceAction::SwarmNewSession { host: None });
    items.push(MenuItem::Custom(CustomMenuItem::new(
        "New Session",
        move |ctx| ctx.dispatch_global_action("root_view:swarm_show", &new_session),
        no_updates,
        None,
    )));
    items.push(new_window);
    Menu::new("New Window", items)
}

fn custom_shortcut(action: CustomAction) -> Option<Keystroke> {
    trigger_to_keystroke(&Trigger::Custom(action.into()))
}

fn default_name(action: CustomAction, ctx: &AppContext) -> String {
    ctx.description_for_custom_action(action.into(), bindings::MAC_MENUS_CONTEXT)
        .unwrap_or_else(|| {
            debug_assert!(false, "action should have a name: {action:?}");
            "<NO DESCRIPTION>".into()
        })
}

fn non_updateable_custom_item(action: CustomAction, ctx: &AppContext) -> MenuItem {
    MenuItem::Custom(CustomMenuItem::new(
        &default_name(action, ctx),
        custom_action_dispatcher(action),
        no_updates,
        custom_shortcut(action),
    ))
}

/// Return a Custom Menu Item whose CustomAction can be updated and
/// whose checkmark status is determined by
/// the bool result of should_be_checked, a provided closure
fn updateable_custom_item_with_checkmark(
    action: CustomAction,
    ctx: &AppContext,
    should_be_checked: Box<CheckmarkStatusGetter>,
) -> MenuItem {
    MenuItem::Custom(CustomMenuItem::new(
        &default_name(action, ctx),
        custom_action_dispatcher(action),
        custom_action_updater(action, should_be_checked),
        custom_shortcut(action),
    ))
}

/// Return a Custom Menu Item whose CustomAction can be updated
/// and is always unchecked
fn updateable_custom_item_without_checkmark(action: CustomAction, ctx: &AppContext) -> MenuItem {
    updateable_custom_item_with_checkmark(action, ctx, Box::new(|_| false))
}

fn make_new_app_menu(ctx: &AppContext) -> Menu {
    if crate::swarm::SWARM_CHROME {
        return make_swarm_app_menu(ctx);
    }
    let mut menu_items = vec![updateable_custom_item_without_checkmark(
        CustomAction::ShowAboutWarp,
        ctx,
    )];

    if !FeatureFlag::AvatarInTabBar.is_enabled() {
        menu_items.push(updateable_custom_item_without_checkmark(
            CustomAction::ToggleResourceCenter,
            ctx,
        ))
    }

    menu_items.extend([
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::ReferAFriend, ctx),
        MenuItem::Separator,
    ]);

    let preferences_menu_items = vec![
        updateable_custom_item_without_checkmark(CustomAction::ShowSettings, ctx),
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::ToggleKeybindingsPage, ctx),
        updateable_custom_item_without_checkmark(CustomAction::ConfigureKeybindings, ctx),
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::ShowAppearance, ctx),
        MenuItem::Separator,
    ];

    menu_items.push(MenuItem::Custom(CustomMenuItem::new_with_submenu(
        "Preferences",
        |_| (),
        no_updates,
        None,
        preferences_menu_items,
    )));

    if FeatureFlag::Changelog.is_enabled() {
        menu_items.push(updateable_custom_item_without_checkmark(
            CustomAction::ViewChangelog,
            ctx,
        ));
    }

    #[cfg(target_os = "macos")]
    {
        menu_items.push(MenuItem::Services);
    }

    menu_items.push(MenuItem::Separator);
    menu_items.push(link_menu_item(
        "Privacy Policy...",
        links::PRIVACY_POLICY_URL.into(),
    ));

    let debug_menu_items = debug_menu_items();
    if !debug_menu_items.is_empty() {
        menu_items.push(MenuItem::Custom(CustomMenuItem::new_with_submenu(
            "Debug",
            |_| (),
            no_updates,
            None,
            debug_menu_items,
        )));
    }

    menu_items.push(MenuItem::Separator);
    menu_items.push(MenuItem::Standard(StandardAction::Hide));
    menu_items.push(MenuItem::Standard(StandardAction::HideOtherApps));
    menu_items.push(MenuItem::Standard(StandardAction::ShowAllApps));
    menu_items.push(MenuItem::Separator);
    menu_items.push(MenuItem::Custom(CustomMenuItem::new(
        "Set Swarm as Default Terminal",
        move |ctx| {
            DefaultTerminal::handle(ctx).update(ctx, |default_terminal, ctx| {
                default_terminal.make_warp_default(ctx)
            });
        },
        move |_props, ctx| {
            let default_terminal = DefaultTerminal::handle(ctx).as_ref(ctx);
            MenuItemPropertyChanges {
                disabled: Some(
                    !DefaultTerminal::can_warp_become_default()
                        || default_terminal.is_warp_default(),
                ),
                ..Default::default()
            }
        },
        None,
    )));
    menu_items.push(MenuItem::Separator);
    menu_items.push(MenuItem::Custom(CustomMenuItem::new(
        "Log out",
        auth::maybe_log_out,
        move |_, ctx| {
            let is_anonymous = AuthStateProvider::handle(ctx)
                .as_ref(ctx)
                .get()
                .is_anonymous_or_logged_out();
            MenuItemPropertyChanges {
                disabled: Some(is_anonymous),
                ..Default::default()
            }
        },
        None,
    )));
    menu_items.push(MenuItem::Standard(StandardAction::Quit));
    Menu::new(crate::swarm::APP_NAME, menu_items)
}

fn make_new_file_menu(ctx: &AppContext) -> Menu {
    let mut file_menu_options = make_new_elements_menu_items(ctx);
    if crate::swarm::SWARM_CHROME {
        // No agent tabs (Warp AI), and closed tabs aren't held for undo: their
        // sessions keep running and are reopened from the detached list.
        file_menu_options.retain(|item| {
            !matches!(item, MenuItem::Custom(c) if ["New Agent Tab", "Reopen closed session"].contains(&c.properties.name.as_str()))
        });
        file_menu_options = file_menu_options
            .into_iter()
            .map(|item| match &item {
                MenuItem::Custom(c) if c.properties.name == "New Terminal Tab" => swarm_relabel(item, "New Session"),
                _ => item,
            })
            .collect();
        file_menu_options.insert(2, swarm_new_session_on_host_menu());
        file_menu_options.insert(3, swarm_workspace_item_with_key("Open Session…", WorkspaceAction::SwarmShowPicker, Some("cmd-o")));
        // Go to Anything: the navigation palette finds open tabs, sessions by
        // state, detached sessions on every host and folders for new sessions.
        file_menu_options.insert(
            4,
            swarm_workspace_item_with_key(
                "Go to Anything…",
                WorkspaceAction::TogglePalette {
                    mode: crate::palette::PaletteMode::Navigation,
                    source: crate::server::telemetry::PaletteSource::Keybinding,
                },
                Some("cmd-p"),
            ),
        );
        file_menu_options.extend([
            MenuItem::Separator,
            // ⇧⌘K (DESIGN §9b) clears lines in the input editor and ⌃⌘K opens
            // the keyboard shortcuts; ⌃⌘H (host) is free.
            swarm_workspace_item_with_key("New Agent…", WorkspaceAction::SwarmNewAgent, Some("ctrl-cmd-a")),
            swarm_workspace_item_with_key("Connect to Host…", WorkspaceAction::SwarmShowConnect, Some("ctrl-cmd-h")),
            MenuItem::Separator,
            swarm_workspace_item("Start Layout…", WorkspaceAction::SwarmChooseLayout),
            swarm_workspace_item("Save Tab as Layout…", WorkspaceAction::SwarmSaveLayout),
        ]);
    }
    file_menu_options.extend([
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::OpenRepository, ctx),
        MenuItem::Custom(CustomMenuItem::new_with_submenu(
            "Open Recent",
            |_| (),
            |_props, ctx| {
                let recent_repos = generate_recent_repos_for_menu(ctx);
                MenuItemPropertyChanges {
                    submenu: Some(Some(make_recent_repos_menu_items(ctx))),
                    disabled: Some(recent_repos.is_empty()),
                    ..Default::default()
                }
            },
            None,
            vec![],
        )),
        MenuItem::Separator,
        if crate::swarm::SWARM_CHROME {
            // Closing detaches: the session keeps running.
            swarm_relabel(updateable_custom_item_without_checkmark(CustomAction::CloseCurrentSession, ctx), "Close Tab")
        } else {
            updateable_custom_item_without_checkmark(CustomAction::CloseCurrentSession, ctx)
        },
        updateable_custom_item_without_checkmark(CustomAction::CloseWindow, ctx),
    ]);

    Menu::new("File", file_menu_options)
}

fn make_new_edit_menu(ctx: &AppContext) -> Menu {
    let mut edit_menu_items = vec![];

    let group_1 = vec![
        updateable_custom_item_without_checkmark(CustomAction::Undo, ctx),
        updateable_custom_item_without_checkmark(CustomAction::Redo, ctx),
    ];
    let group_2 = vec![
        updateable_custom_item_without_checkmark(CustomAction::Cut, ctx),
        updateable_custom_item_without_checkmark(CustomAction::Copy, ctx),
        updateable_custom_item_without_checkmark(CustomAction::Paste, ctx),
        updateable_custom_item_without_checkmark(CustomAction::SelectAll, ctx),
        updateable_custom_item_without_checkmark(CustomAction::ClearEditor, ctx),
    ];
    let group_3 = vec![
        updateable_custom_item_without_checkmark(CustomAction::AddNextOccurrence, ctx),
        updateable_custom_item_without_checkmark(CustomAction::AddCursorAbove, ctx),
        updateable_custom_item_without_checkmark(CustomAction::AddCursorBelow, ctx),
    ];
    let group_4 = vec![
        updateable_custom_item_without_checkmark(CustomAction::Find, ctx),
        updateable_custom_item_without_checkmark(CustomAction::GoToLine, ctx),
        updateable_custom_item_without_checkmark(CustomAction::FocusInput, ctx),
    ];
    let group_5 = vec![
        MenuItem::Custom(CustomMenuItem::new(
            "Use Swarm's Prompt",
            move |ctx| ctx.dispatch_global_action("app:toggle_user_ps1", &()),
            move |_props, ctx| MenuItemPropertyChanges {
                checked: Some(
                    SessionSettings::handle(ctx).read(ctx, |session_settings, _ctx| {
                        !session_settings.honor_ps1.value()
                    }),
                ),
                ..Default::default()
            },
            None,
        )),
        MenuItem::Custom(CustomMenuItem::new(
            "Copy on Select within the Terminal",
            move |ctx| {
                ctx.dispatch_global_action("app:toggle_copy_on_select", &());
            },
            move |_props, ctx| MenuItemPropertyChanges {
                checked: Some(
                    SelectionSettings::handle(ctx)
                        .as_ref(ctx)
                        .copy_on_select_enabled(),
                ),
                ..Default::default()
            },
            None,
        )),
    ];

    edit_menu_items.extend(group_1);
    edit_menu_items.push(MenuItem::Separator);
    edit_menu_items.extend(group_2);
    edit_menu_items.push(MenuItem::Separator);
    edit_menu_items.extend(group_3);
    edit_menu_items.push(MenuItem::Separator);
    edit_menu_items.extend(group_4);
    edit_menu_items.push(MenuItem::Separator);

    edit_menu_items.push(MenuItem::Custom(CustomMenuItem::new_with_submenu(
        "Synchronize Inputs",
        |_| (),
        no_updates,
        None,
        vec![
            updateable_custom_item_without_checkmark(
                CustomAction::ToggleSyncAllTerminalInputsInAllTabs,
                ctx,
            ),
            updateable_custom_item_without_checkmark(
                CustomAction::ToggleSyncTerminalInputsInCurrentTab,
                ctx,
            ),
            updateable_custom_item_with_checkmark(
                CustomAction::DisableSyncTerminalInputs,
                ctx,
                Box::new(
                    |ctx| match WindowManager::handle(ctx).as_ref(ctx).active_window() {
                        Some(window_id) => SyncedInputState::handle(ctx)
                            .read(ctx, |status, _| !status.is_syncing_any_inputs(window_id)),
                        _ => false,
                    },
                ),
            ),
        ],
    )));
    edit_menu_items.push(MenuItem::Separator);

    edit_menu_items.extend(group_5);

    Menu::new("Edit", edit_menu_items)
}

fn make_new_view_menu(ctx: &AppContext) -> Menu {
    let mut items = Vec::new();
    if crate::swarm::SWARM_CHROME {
        // Sessions in the sidebar, or as tabs across the title bar.
        items.push(swarm_workspace_item_with_key(
            "Show or Hide Sessions Sidebar",
            WorkspaceAction::ToggleVerticalTabsPanel,
            Some("ctrl-cmd-s"),
        ));
        // A floating terminal over everything, shown and hidden from here:
        // the hotkey window, whose tabs are daemon sessions like any others.
        items.push(MenuItem::Custom(CustomMenuItem::new(
            "Scratch Terminal",
            |ctx| {
                let handles = crate::GlobalResourceHandlesProvider::as_ref(ctx).get().clone();
                ctx.dispatch_global_action("root_view:toggle_quake_mode_window", &handles);
            },
            |_props, _ctx| MenuItemPropertyChanges::default(),
            Keystroke::parse("alt-cmd-t").ok(),
        )));
        items.push(swarm_workspace_item("Import Theme…", WorkspaceAction::SwarmImportTheme));
        items.push(swarm_workspace_item_with_key(
            "Show Activity",
            WorkspaceAction::SwarmToggleActivity,
            Some("cmd-."),
        ));
        #[cfg(unix)]
        items.push(MenuItem::Custom(CustomMenuItem::new(
            "Agent Board",
            |ctx| ctx.dispatch_global_action("root_view:workspace_action", &WorkspaceAction::SwarmToggleAgentBoard),
            |_props, ctx| MenuItemPropertyChanges {
                disabled: Some(WindowManager::handle(ctx).as_ref(ctx).active_window().is_none()),
                checked: Some(crate::swarm::board::is_on() || crate::swarm::panels::has(crate::swarm::board::PANEL)),
                ..Default::default()
            },
            None,
        )));
        items.push(swarm_workspace_item_with_key(
            "Filter Sessions…",
            WorkspaceAction::SwarmFocusSessionFilter,
            Some("alt-cmd-f"),
        ));
    }
    if !crate::swarm::SWARM_CHROME {
        items.push(updateable_custom_item_without_checkmark(CustomAction::ToggleWarpDrive, ctx));
    }
    items.extend(vec![
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::CommandPalette, ctx),
        updateable_custom_item_without_checkmark(CustomAction::NavigationPalette, ctx),
        updateable_custom_item_without_checkmark(CustomAction::LaunchConfigPalette, ctx),
        updateable_custom_item_without_checkmark(CustomAction::FilesPalette, ctx),
        updateable_custom_item_without_checkmark(CustomAction::ToggleProjectExplorer, ctx),
        updateable_custom_item_without_checkmark(CustomAction::ToggleConversationListView, ctx),
        updateable_custom_item_without_checkmark(CustomAction::ToggleGlobalSearch, ctx),
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::History, ctx),
        updateable_custom_item_without_checkmark(CustomAction::CommandSearch, ctx),
        updateable_custom_item_without_checkmark(CustomAction::Workflows, ctx),
        MenuItem::Separator,
        MenuItem::Custom(CustomMenuItem::new(
            "Toggle Mouse Reporting",
            move |ctx| {
                ctx.dispatch_global_action("workspace:toggle_mouse_reporting", &());
            },
            move |_props, ctx| {
                let mouse_reporting_enabled = AltScreenReporting::handle(ctx)
                    .as_ref(ctx)
                    .mouse_reporting_enabled
                    .value();
                MenuItemPropertyChanges {
                    checked: Some(*mouse_reporting_enabled),
                    ..Default::default()
                }
            },
            None,
        )),
        MenuItem::Custom(CustomMenuItem::new(
            "Toggle Scroll Reporting",
            move |ctx| {
                ctx.dispatch_global_action("workspace:toggle_scroll_reporting", &());
            },
            move |_props, ctx| {
                let reporting = AltScreenReporting::handle(ctx).as_ref(ctx);
                MenuItemPropertyChanges {
                    disabled: Some(!*reporting.mouse_reporting_enabled.value()),
                    checked: Some(*reporting.scroll_reporting_enabled.value()),
                    ..Default::default()
                }
            },
            None,
        )),
        MenuItem::Custom(CustomMenuItem::new(
            "Toggle Focus Reporting",
            move |ctx| {
                ctx.dispatch_global_action("workspace:toggle_focus_reporting", &());
            },
            move |_props, ctx| {
                let reporting = AltScreenReporting::handle(ctx).as_ref(ctx);
                MenuItemPropertyChanges {
                    checked: Some(*reporting.focus_reporting_enabled.value()),
                    ..Default::default()
                }
            },
            None,
        )),
    ]);

    let is_compact_mode = matches!(
        TerminalSettings::handle(ctx)
            .as_ref(ctx)
            .spacing_mode
            .value(),
        SpacingMode::Compact
    );

    items.extend([
        MenuItem::Separator,
        MenuItem::Custom(CustomMenuItem::new(
            "Compact Mode",
            move |ctx| {
                TerminalSettings::handle(ctx).update(ctx, |terminal_settings, ctx| {
                    let current_value = *terminal_settings.spacing_mode;
                    report_if_error!(
                        terminal_settings
                            .spacing_mode
                            .set_value(current_value.other_mode(), ctx)
                    );
                });
            },
            move |_props, _| MenuItemPropertyChanges {
                checked: Some(is_compact_mode),
                ..Default::default()
            },
            None,
        )),
        MenuItem::Separator,
    ]);

    if FeatureFlag::UIZoom.is_enabled() {
        items.extend([
            updateable_custom_item_without_checkmark(CustomAction::IncreaseZoom, ctx),
            updateable_custom_item_without_checkmark(CustomAction::DecreaseZoom, ctx),
            updateable_custom_item_without_checkmark(CustomAction::ResetZoom, ctx),
            MenuItem::Separator,
        ]);
    } else {
        items.extend([
            updateable_custom_item_without_checkmark(CustomAction::IncreaseFontSize, ctx),
            updateable_custom_item_without_checkmark(CustomAction::DecreaseFontSize, ctx),
            updateable_custom_item_without_checkmark(CustomAction::ResetFontSize, ctx),
            MenuItem::Separator,
        ]);
    }

    Menu::new("View", items)
}

fn make_new_tab_menu(ctx: &AppContext) -> Menu {
    let rename = updateable_custom_item_without_checkmark(CustomAction::RenameTab, ctx);
    let items = vec![
        // In Swarm the tab's name is its session's name in the daemon.
        if crate::swarm::SWARM_CHROME { swarm_relabel(rename, "Rename Session…") } else { rename },
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::SplitPaneRight, ctx),
        updateable_custom_item_without_checkmark(CustomAction::SplitPaneLeft, ctx),
        updateable_custom_item_without_checkmark(CustomAction::SplitPaneDown, ctx),
        updateable_custom_item_without_checkmark(CustomAction::SplitPaneUp, ctx),
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::MoveTabLeft, ctx),
        updateable_custom_item_without_checkmark(CustomAction::MoveTabRight, ctx),
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::CycleNextSession, ctx),
        updateable_custom_item_without_checkmark(CustomAction::CyclePrevSession, ctx),
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::ActivateNextPane, ctx),
        updateable_custom_item_without_checkmark(CustomAction::ActivatePreviousPane, ctx),
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::ToggleMaximizePane, ctx),
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::CloseTab, ctx),
        updateable_custom_item_without_checkmark(CustomAction::CloseOtherTabs, ctx),
        updateable_custom_item_without_checkmark(CustomAction::CloseTabsRight, ctx),
    ];
    let items = if crate::swarm::SWARM_CHROME {
        let mut items = items;
        // After "Rename Session…" and its separator.
        items.splice(
            1..1,
            [
                swarm_workspace_item_with_key("Mark as Unread", WorkspaceAction::SwarmMarkUnread, Some("alt-cmd-u")),
                swarm_workspace_item("Mute or Unmute Session", WorkspaceAction::SwarmToggleMute),
                MenuItem::Separator,
                swarm_workspace_item("Run Again After Reboot", WorkspaceAction::SwarmToggleRestart),
                swarm_workspace_item("Export Output…", WorkspaceAction::SwarmExportOutput),
                swarm_workspace_item("Start or Stop Recording…", WorkspaceAction::SwarmToggleRecording),
                MenuItem::Separator,
                swarm_workspace_item_with_key("Navigate Back", WorkspaceAction::SwarmNavigateBack, Some("ctrl-cmd-[")),
                swarm_workspace_item_with_key("Navigate Forward", WorkspaceAction::SwarmNavigateForward, Some("ctrl-cmd-]")),
                MenuItem::Separator,
                swarm_workspace_item_with_key("Copy Mode", WorkspaceAction::SwarmCopyMode, Some("cmd-shift-X")),
                swarm_workspace_item_with_key("Go to Directory…", WorkspaceAction::SwarmChooseDirectory, Some("cmd-shift-G")),
                swarm_workspace_item_with_key("Find in All Sessions…", WorkspaceAction::SwarmFindInAllSessions, Some("cmd-shift-F")),
                swarm_workspace_item_with_key("Open or Copy by Key", WorkspaceAction::SwarmHints, Some("cmd-shift-H")),
                swarm_workspace_item_with_key("Insert Path…", WorkspaceAction::SwarmInsertPath, Some("cmd-shift-I")),
                swarm_workspace_item_with_key("Quick Look Selection", WorkspaceAction::SwarmQuickLook, Some("cmd-shift-Y")),
            ],
        );
        // Pane housekeeping, before closing tabs.
        let close_at = items.len() - 4;
        items.splice(
            close_at..close_at,
            [
                swarm_workspace_item("Balance Splits", WorkspaceAction::SwarmBalanceSplits),
                swarm_workspace_item("Move Pane to New Tab", WorkspaceAction::SwarmMovePaneToNewTab),
                swarm_workspace_item("Rename Pane…", WorkspaceAction::SwarmChoosePaneName),
                swarm_workspace_item("Move Pane to Tab…", WorkspaceAction::SwarmChooseTabForPane),
                swarm_workspace_item("Move Pane to New Window", WorkspaceAction::SwarmMovePaneToNewWindow),
                swarm_workspace_item("Move Tab to New Window", WorkspaceAction::SwarmMoveTabToNewWindow),
                swarm_workspace_item("Close Other Panes", WorkspaceAction::SwarmCloseOtherPanes),
            ],
        );
        items
    } else {
        items
    };
    Menu::new(if crate::swarm::SWARM_CHROME { "Session" } else { "Tab" }, items)
}

fn make_new_ai_menu(ctx: &AppContext) -> Menu {
    let mut items = vec![updateable_custom_item_without_checkmark(
        CustomAction::NewAgentModePane,
        ctx,
    )];

    items.push(updateable_custom_item_without_checkmark(
        CustomAction::AttachSelectionAsAgentModeContext,
        ctx,
    ));

    items.extend([
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::AISearch, ctx),
    ]);

    if FeatureFlag::AIRules.is_enabled() {
        items.extend([
            MenuItem::Separator,
            updateable_custom_item_without_checkmark(CustomAction::OpenAIFactCollection, ctx),
        ]);
    }

    if FeatureFlag::McpServer.is_enabled() && ContextFlag::ShowMCPServers.is_enabled() {
        items.push(updateable_custom_item_without_checkmark(
            CustomAction::OpenMCPServerCollection,
            ctx,
        ));
    }

    Menu::new("AI", items)
}

fn make_new_blocks_menu(ctx: &AppContext) -> Menu {
    let mut items = vec![
        updateable_custom_item_without_checkmark(CustomAction::ClearBlocks, ctx),
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::SelectBlockAbove, ctx),
        updateable_custom_item_without_checkmark(CustomAction::SelectBlockBelow, ctx),
        updateable_custom_item_without_checkmark(CustomAction::SelectAllBlocks, ctx),
        MenuItem::Separator,
    ];
    items.push(updateable_custom_item_without_checkmark(
        CustomAction::ScrollToTopOfSelectedBlocks,
        ctx,
    ));
    items.push(updateable_custom_item_without_checkmark(
        CustomAction::ScrollToBottomOfSelectedBlocks,
        ctx,
    ));
    items.push(MenuItem::Separator);
    // swarm-term: sharing blocks is a Warp server feature.
    if !crate::swarm::HIDE_WARP_SERVICES {
        items.extend([
            updateable_custom_item_without_checkmark(CustomAction::CreateBlockPermalink, ctx),
            non_updateable_custom_item(CustomAction::ViewSharedBlocks, ctx),
        ]);
    }
    items.extend([
        updateable_custom_item_without_checkmark(CustomAction::ToggleBookmarkBlock, ctx),
        updateable_custom_item_without_checkmark(CustomAction::FindWithinBlock, ctx),
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::CopyBlock, ctx),
        updateable_custom_item_without_checkmark(CustomAction::CopyBlockCommand, ctx),
        updateable_custom_item_without_checkmark(CustomAction::CopyBlockOutput, ctx),
    ]);

    let debug_items = block_menu_debug_items();
    if !debug_items.is_empty() {
        items.push(MenuItem::Separator);
        items.extend(debug_items);
    }

    Menu::new("Blocks", items)
}

fn make_new_drive_menu(ctx: &AppContext) -> Menu {
    let mut items = vec![
        updateable_custom_item_without_checkmark(CustomAction::NewPersonalWorkflow, ctx),
        updateable_custom_item_without_checkmark(CustomAction::NewPersonalNotebook, ctx),
        updateable_custom_item_without_checkmark(CustomAction::NewPersonalAIPrompt, ctx),
    ];
    items.push(updateable_custom_item_without_checkmark(
        CustomAction::NewPersonalEnvVars,
        ctx,
    ));
    items.extend([
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::NewTeamWorkflow, ctx),
        updateable_custom_item_without_checkmark(CustomAction::NewTeamNotebook, ctx),
        updateable_custom_item_without_checkmark(CustomAction::NewTeamAIPrompt, ctx),
    ]);
    items.push(updateable_custom_item_without_checkmark(
        CustomAction::NewTeamEnvVars,
        ctx,
    ));
    items.extend([
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::ToggleWarpDrive, ctx),
        updateable_custom_item_without_checkmark(CustomAction::SearchDrive, ctx),
        updateable_custom_item_without_checkmark(CustomAction::OpenTeamSettings, ctx),
        updateable_custom_item_without_checkmark(CustomAction::OpenAIFactCollection, ctx),
        updateable_custom_item_without_checkmark(CustomAction::OpenMCPServerCollection, ctx),
    ]);

    items.push(updateable_custom_item_without_checkmark(
        CustomAction::SharePaneContents,
        ctx,
    ));

    if FeatureFlag::CreatingSharedSessions.is_enabled() {
        items.extend([
            MenuItem::Separator,
            updateable_custom_item_without_checkmark(CustomAction::ShareCurrentSession, ctx),
        ])
    }

    Menu::new("Drive", items)
}

/// Returns [`MenuItem`]s that aid debugging to be included in the Block menu.
fn block_menu_debug_items() -> Vec<MenuItem> {
    let mut items = vec![];
    if FeatureFlag::ToggleBootstrapBlock.is_enabled() {
        items.push(toggle_bootstrap_block_menu_item());
    }

    items.push(MenuItem::Custom(CustomMenuItem::new(
        SHOW_IN_BAND_COMMAND_BLOCKS_MENU_ITEM_NAME,
        move |ctx| {
            let handle = BlockVisibilitySettings::handle(ctx);
            handle.update(ctx, |block_visibility_settings, ctx| {
                let new_value = !block_visibility_settings
                    .should_show_in_band_command_blocks
                    .value();
                if let Err(e) = block_visibility_settings
                    .should_show_in_band_command_blocks
                    .set_value(new_value, ctx)
                {
                    report_error!(
                        e.context("Failed to persist 'Show in-band command blocks' setting")
                    );
                }
            });
        },
        move |_props, ctx| {
            let name = if BlockVisibilitySettings::handle(ctx).read(ctx, |settings, _ctx| {
                *settings.should_show_in_band_command_blocks.value()
            }) {
                HIDE_IN_BAND_COMMAND_BLOCKS_MENU_ITEM_NAME.to_owned()
            } else {
                SHOW_IN_BAND_COMMAND_BLOCKS_MENU_ITEM_NAME.to_owned()
            };

            MenuItemPropertyChanges {
                name: Some(name),
                ..Default::default()
            }
        },
        None,
    )));

    items.push(MenuItem::Custom(CustomMenuItem::new(
        SHOW_SSH_COMMAND_BLOCKS_MENU_ITEM_NAME,
        move |ctx| {
            let handle = BlockVisibilitySettings::handle(ctx);
            handle.update(ctx, |block_visibility_settings, ctx| {
                let new_value = !block_visibility_settings.should_show_ssh_block.value();
                if let Err(e) = block_visibility_settings
                    .should_show_ssh_block
                    .set_value(new_value, ctx)
                {
                    report_error!(e.context("Failed to persist 'Show ssh command blocks' setting"));
                }
            });
        },
        move |_props, ctx| {
            let name = if BlockVisibilitySettings::handle(ctx).read(ctx, |settings, _ctx| {
                *settings.should_show_ssh_block.value()
            }) {
                HIDE_SSH_COMMAND_BLOCKS_MENU_ITEM_NAME.to_owned()
            } else {
                SHOW_SSH_COMMAND_BLOCKS_MENU_ITEM_NAME.to_owned()
            };

            MenuItemPropertyChanges {
                name: Some(name),
                ..Default::default()
            }
        },
        None,
    )));

    items
}

fn toggle_bootstrap_block_menu_item() -> MenuItem {
    MenuItem::Custom(CustomMenuItem::new(
        SHOW_BOOTSTRAP_BLOCK_MENU_ITEM_NAME,
        move |ctx| {
            BlockVisibilitySettings::handle(ctx).update(ctx, |block_visibility_settings, ctx| {
                let new_value = !block_visibility_settings
                    .should_show_bootstrap_block
                    .value();
                if let Err(e) = block_visibility_settings
                    .should_show_bootstrap_block
                    .set_value(new_value, ctx)
                {
                    report_error!(e.context("Failed to persist 'Show bootstrap block' setting"));
                }
            });
        },
        move |_props, ctx| {
            let name = if BlockVisibilitySettings::handle(ctx).read(ctx, |settings, _ctx| {
                *settings.should_show_bootstrap_block.value()
            }) {
                HIDE_BOOTSTRAP_BLOCK_MENU_ITEM_NAME.to_owned()
            } else {
                SHOW_BOOTSTRAP_BLOCK_MENU_ITEM_NAME.to_owned()
            };

            MenuItemPropertyChanges {
                name: Some(name),
                ..Default::default()
            }
        },
        None,
    ))
}

fn make_new_window_menu() -> Menu {
    Menu::new(
        "Window",
        vec![
            MenuItem::Standard(StandardAction::Minimize),
            MenuItem::Standard(StandardAction::Zoom),
            MenuItem::Standard(StandardAction::ToggleFullScreen),
            MenuItem::Separator,
            MenuItem::Standard(StandardAction::BringAllToFront),
        ],
    )
}

fn debug_menu_items() -> Vec<MenuItem> {
    let mut debug_menu_items = vec![];

    if FeatureFlag::DebugMode.is_enabled() {
        debug_menu_items.push(MenuItem::Custom(CustomMenuItem::new(
            ENABLE_SHELL_DEBUG_MODE_MENU_ITEM_NAME,
            move |ctx| {
                DebugSettings::handle(ctx).update(ctx, |debug_settings, ctx| {
                    let new_value = !debug_settings.is_shell_debug_mode_enabled.value();
                    if let Err(e) = debug_settings
                        .is_shell_debug_mode_enabled
                        .set_value(new_value, ctx)
                    {
                        report_error!(e.context("Failed to persist 'Debug mode' setting"));
                    }
                });
            },
            move |_props, ctx| {
                let name = if DebugSettings::handle(ctx).read(ctx, |settings, _ctx| {
                    *settings.is_shell_debug_mode_enabled.value()
                }) {
                    DISABLE_SHELL_DEBUG_MODE_MENU_ITEM_NAME.to_owned()
                } else {
                    ENABLE_SHELL_DEBUG_MODE_MENU_ITEM_NAME.to_owned()
                };

                MenuItemPropertyChanges {
                    name: Some(name),
                    ..Default::default()
                }
            },
            None,
        )));

        debug_menu_items.push(MenuItem::Custom(CustomMenuItem::new(
            ENABLE_PTY_RECORDING,
            move |ctx| {
                DebugSettings::handle(ctx).update(ctx, |debug_settings, ctx| {
                    let new_value = !debug_settings.recording_mode.value();
                    let _ = debug_settings.recording_mode.set_value(new_value, ctx);
                });
            },
            move |_props, ctx| {
                let name = if DebugSettings::handle(ctx)
                    .read(ctx, |settings, _ctx| *settings.recording_mode.value())
                {
                    DISABLE_PTY_RECORDING.to_owned()
                } else {
                    ENABLE_PTY_RECORDING.to_owned()
                };

                MenuItemPropertyChanges {
                    name: Some(name),
                    ..Default::default()
                }
            },
            None,
        )));

        debug_menu_items.push(MenuItem::Custom(CustomMenuItem::new(
            ENABLE_IN_BAND_GENERATORS_MENU_ITEM_NAME,
            move |ctx| {
                DebugSettings::handle(ctx).update(ctx, |debug_settings, ctx| {
                    let new_value = !debug_settings
                        .are_in_band_generators_for_all_sessions_enabled
                        .value();
                    if let Err(e) = debug_settings
                        .are_in_band_generators_for_all_sessions_enabled
                        .set_value(new_value, ctx)
                    {
                        report_error!(
                            e.context("Failed to persist 'Enable in-band generators' setting")
                        );
                    }
                });
            },
            move |_props, ctx| {
                let name = if DebugSettings::handle(ctx).read(ctx, |settings, _ctx| {
                    *settings
                        .are_in_band_generators_for_all_sessions_enabled
                        .value()
                }) {
                    DISABLE_IN_BAND_GENERATORS_MENU_ITEM_NAME.to_owned()
                } else {
                    ENABLE_IN_BAND_GENERATORS_MENU_ITEM_NAME.to_owned()
                };

                MenuItemPropertyChanges {
                    name: Some(name),
                    ..Default::default()
                }
            },
            None,
        )));

        if !FeatureFlag::ToggleBootstrapBlock.is_enabled() {
            debug_menu_items.push(toggle_bootstrap_block_menu_item());
        }

        debug_menu_items.push(MenuItem::Custom(CustomMenuItem::new(
            "Manually Toggle Network Status",
            move |ctx| ctx.dispatch_global_action("workspace:toggle_debug_network_status", &()),
            no_updates,
            None,
        )));

        debug_menu_items.push(MenuItem::Custom(CustomMenuItem::new(
            EXPORT_DEFAULT_SETTINGS_CSV_MENU_ITEM_NAME,
            move |ctx| {
                let default_settings = SettingsManager::handle(ctx).as_ref(ctx).default_values();
                let mut writer = Writer::from_writer(
                    File::create(
                        dirs::home_dir()
                            .unwrap_or_default()
                            .join(SETTINGS_CSV_FILE_NAME),
                    )
                    .expect("Failed to create settings csv file"),
                );
                writer
                    .write_record(["storage_key", "value"])
                    .expect("Failed to write header record");
                for (storage_key, value) in default_settings {
                    log::debug!("Writing setting: {storage_key} = {value}");
                    writer
                        .write_record(&[storage_key, value])
                        .expect("Failed to write settings record");
                }
                let _ = writer.flush();
            },
            no_updates,
            None,
        )));

        debug_menu_items.push(MenuItem::Custom(CustomMenuItem::new(
            "Create anonymous user",
            move |ctx| ctx.dispatch_global_action("workspace:debug_create_anonymous_user", &()),
            no_updates,
            None,
        )));
    }

    if FeatureFlag::RuntimeFeatureFlags.is_enabled() {
        debug_menu_items.extend(runtime_flags_menu_items());
    }

    debug_menu_items
}

fn link_menu_item(title: &'static str, link: Cow<'static, str>) -> MenuItem {
    MenuItem::Custom(CustomMenuItem::new(
        title,
        move |ctx| {
            ctx.open_url(&link);
        },
        no_updates,
        None,
    ))
}

fn feedback_menu_item() -> MenuItem {
    MenuItem::Custom(CustomMenuItem::new(
        "Send Feedback...",
        move |ctx| {
            // Route through the root-view action so workspace windows can open the
            // guided AI flow, while non-workspace windows still fall back to the
            // browser-based feedback form.
            ctx.dispatch_global_action("root_view:send_feedback", &());
        },
        no_updates,
        None,
    ))
}

fn make_new_help_menu() -> Menu {
    if crate::swarm::SWARM_CHROME {
        return Menu::new(
            "Help",
            vec![
                link_menu_item("Swarm on GitHub…", crate::swarm::REPO_URL.into()),
                link_menu_item("Design Notes…", format!("{}/blob/main/docs/DESIGN.md", crate::swarm::REPO_URL).into()),
                link_menu_item("Report an Issue…", format!("{}/issues", crate::swarm::REPO_URL).into()),
                MenuItem::Separator,
                MenuItem::Custom(CustomMenuItem::new(
                    "Copy Debug Info",
                    |ctx| ctx.dispatch_global_action("root_view:swarm_show", &Some(WorkspaceAction::SwarmCopyDebugInfo)),
                    no_updates,
                    None,
                )),
            ],
        );
    }
    Menu::new(
        "Help",
        vec![
            feedback_menu_item(),
            link_menu_item("Swarm Documentation...", links::USER_DOCS_URL.into()),
            link_menu_item("GitHub Issues...", links::GITHUB_ISSUES_URL.into()),
            link_menu_item("Join our Slack community...", links::SLACK_URL.into()),
        ],
    )
}

fn make_launch_config_menu_items(ctx: &mut AppContext) -> Vec<MenuItem> {
    let mut launch_config_menu_items = vec![];

    let launch_configs = WarpConfig::handle(ctx).as_ref(ctx).launch_configs();
    for config in launch_configs {
        launch_config_menu_items.push(MenuItem::Custom(CustomMenuItem::new(
            &config.name,
            enclose!((config) move |ctx| {
                ctx.dispatch_global_action(
                    "root_view:open_launch_config",
                    &OpenLaunchConfigArg {
                        launch_config: config.clone(),
                        ui_location: LaunchConfigUiLocation::AppMenu,
                        open_in_active_window: false,
                    }
                );
                ctx.dispatch_global_action("workspace:save_app", &());
            }),
            no_updates,
            None,
        )));
    }

    if !launch_config_menu_items.is_empty() {
        launch_config_menu_items.push(MenuItem::Separator);
    }

    // TODO(vorporeal): use non_updateable_custom_item() here instead
    launch_config_menu_items.push(MenuItem::Custom(CustomMenuItem::new(
        "Save New...",
        custom_action_dispatcher(CustomAction::SaveCurrentConfig),
        no_updates,
        custom_shortcut(CustomAction::SaveCurrentConfig),
    )));

    launch_config_menu_items
}

fn make_new_elements_menu_items(ctx: &AppContext) -> Vec<MenuItem> {
    // Dynamically assign the workspace:new_tab keystroke (cmd-t) to whichever item
    // matches the user's "Default mode for new sessions" setting. The non-default item
    // shows its dedicated keystroke instead.
    let mut new_elements_menu = vec![
        MenuItem::Custom(CustomMenuItem::new(
            "New Window",
            open_new_window,
            move |_props: &MenuItemProperties, ctx: &mut AppContext| {
                let mut changes = MenuItemPropertyChanges::default();
                let trigger = Trigger::Custom(CustomAction::AddWindow.into());
                let binding = ctx
                    .get_key_bindings()
                    .find(|b| b.trigger == &trigger || b.original_trigger == Some(&trigger));
                if let Some(binding) = binding {
                    changes.keystroke = Some(bindings::trigger_to_keystroke(binding.trigger));
                }
                changes
            },
            Some(Keystroke::parse("cmd-n").expect("Valid keystroke")),
        )),
        MenuItem::Custom(CustomMenuItem::new(
            "New Terminal Tab",
            open_new_default_tab_or_window,
            move |_props: &MenuItemProperties, ctx: &mut AppContext| {
                let mut changes = MenuItemPropertyChanges::default();
                let is_default_session_mode_agent =
                    AISettings::handle(ctx).read(ctx, |ai_settings, ctx| {
                        ai_settings.is_any_ai_enabled(ctx)
                            && ai_settings.default_session_mode(ctx) == DefaultSessionMode::Agent
                    });
                let trigger = if is_default_session_mode_agent {
                    Trigger::Custom(CustomAction::NewTerminalTab.into())
                } else {
                    Trigger::Custom(CustomAction::NewTab.into())
                };
                let binding = ctx
                    .get_key_bindings()
                    .find(|b| b.trigger == &trigger || b.original_trigger == Some(&trigger));
                if let Some(binding) = binding {
                    changes.keystroke = Some(bindings::trigger_to_keystroke(binding.trigger));
                }
                changes
            },
            Some(Keystroke::parse("cmd-t").expect("Valid keystroke")),
        )),
        MenuItem::Custom(CustomMenuItem::new(
            "New Agent Tab",
            open_new_agent_tab_or_window,
            move |_props: &MenuItemProperties, ctx: &mut AppContext| {
                let mut changes = MenuItemPropertyChanges::default();
                let (is_any_ai_enabled, is_default_session_mode_agent) = AISettings::handle(ctx)
                    .read(ctx, |ai_settings, ctx| {
                        let enabled = ai_settings.is_any_ai_enabled(ctx);
                        let agent = enabled
                            && ai_settings.default_session_mode(ctx) == DefaultSessionMode::Agent;
                        (enabled, agent)
                    });
                if !is_any_ai_enabled {
                    changes.disabled = Some(true);
                    return changes;
                }
                let trigger = if is_default_session_mode_agent {
                    Trigger::Custom(CustomAction::NewTab.into())
                } else {
                    Trigger::Custom(CustomAction::NewAgentTab.into())
                };
                let binding = ctx
                    .get_key_bindings()
                    .find(|b| b.trigger == &trigger || b.original_trigger == Some(&trigger));
                if let Some(binding) = binding {
                    changes.keystroke = Some(bindings::trigger_to_keystroke(binding.trigger));
                }
                changes
            },
            None,
        )),
        non_updateable_custom_item(CustomAction::NewFile, ctx),
    ];

    let reopen_session_action_updater =
        custom_action_updater(CustomAction::ReopenClosedSession, Box::new(|_| false));
    new_elements_menu.push(MenuItem::Custom(CustomMenuItem::new(
        "Reopen closed session",
        |ctx| {
            UndoCloseStack::handle(ctx).update(ctx, |stack, ctx| {
                stack.undo_close(ctx);
            });
        },
        move |props, ctx| {
            let mut changes = reopen_session_action_updater(props, ctx);
            changes.disabled = Some(UndoCloseStack::handle(ctx).as_ref(ctx).is_empty());
            changes
        },
        Some(Keystroke::parse("cmd-shift-T").expect("Valid keystroke")),
    )));

    new_elements_menu.push(MenuItem::Custom(CustomMenuItem::new_with_submenu(
        "Launch Configurations",
        |_| (),
        |_props, ctx| MenuItemPropertyChanges {
            submenu: Some(Some(make_launch_config_menu_items(ctx))),
            ..Default::default()
        },
        None,
        vec![],
    )));

    new_elements_menu
}

/// \return a callback that dispatches a CustomAction, appropriate for plugging into a CustomMenuItem.
fn custom_action_dispatcher(action: CustomAction) -> impl Fn(&mut AppContext) + 'static {
    move |ctx| {
        if let Some(wid) = WindowManager::handle(ctx).as_ref(ctx).active_window() {
            ctx.dispatch_custom_action(action, wid)
        }
    }
}

/// Dispatch events to open the user's default tab type in the active window
/// or make a new window if there is no active window.
fn open_new_default_tab_or_window(ctx: &mut AppContext) {
    match WindowManager::handle(ctx).as_ref(ctx).active_window() {
        Some(wid) => ctx.dispatch_custom_action(CustomAction::NewTab, wid),
        _ => open_new_window(ctx),
    }
}

/// Dispatch events to open an agent tab in the active window
/// or make a new window if there is no active window.
fn open_new_agent_tab_or_window(ctx: &mut AppContext) {
    match WindowManager::handle(ctx).as_ref(ctx).active_window() {
        Some(wid) => ctx.dispatch_custom_action(CustomAction::NewAgentTab, wid),
        _ => open_new_window(ctx),
    }
}

/// Dispatch event to open a new Warp window
fn open_new_window(ctx: &mut AppContext) {
    ctx.dispatch_global_action("root_view:open_new", &());
    ctx.dispatch_global_action("workspace:save_app", &());
}

/// No-op updater function for custom menu items that never change.
fn no_updates(_: &MenuItemProperties, _: &mut AppContext) -> MenuItemPropertyChanges {
    Default::default()
}

/// swarm-term: Swarm's app menu. Like Warp's, without the account, referral,
/// resource center, changelog and privacy policy items.
fn make_swarm_app_menu(ctx: &AppContext) -> Menu {
    let mut menu_items = vec![
        updateable_custom_item_without_checkmark(CustomAction::ShowAboutWarp, ctx),
        MenuItem::Custom(CustomMenuItem::new(
            "Check for Updates…",
            |ctx| ctx.dispatch_global_action("root_view:swarm_show", &Some(WorkspaceAction::SwarmCheckForUpdates)),
            no_updates,
            None,
        )),
        MenuItem::Separator,
        updateable_custom_item_without_checkmark(CustomAction::ShowSettings, ctx),
        updateable_custom_item_without_checkmark(CustomAction::ConfigureKeybindings, ctx),
        updateable_custom_item_without_checkmark(CustomAction::ShowAppearance, ctx),
        MenuItem::Custom(CustomMenuItem::new(
            "Open Configuration (init.lua)",
            |ctx| ctx.dispatch_global_action("root_view:swarm_show", &Some(WorkspaceAction::SwarmOpenLuaConfig)),
            no_updates,
            None,
        )),
        MenuItem::Separator,
    ];
    #[cfg(target_os = "macos")]
    menu_items.extend([MenuItem::Services, MenuItem::Separator]);
    let debug_menu_items = debug_menu_items();
    if !debug_menu_items.is_empty() {
        menu_items.push(MenuItem::Custom(CustomMenuItem::new_with_submenu(
            "Debug",
            |_| (),
            no_updates,
            None,
            debug_menu_items,
        )));
        menu_items.push(MenuItem::Separator);
    }
    menu_items.extend([
        MenuItem::Standard(StandardAction::Hide),
        MenuItem::Standard(StandardAction::HideOtherApps),
        MenuItem::Standard(StandardAction::ShowAllApps),
        MenuItem::Separator,
        MenuItem::Custom(CustomMenuItem::new(
            "Set Swarm as Default Terminal",
            move |ctx| {
                DefaultTerminal::handle(ctx).update(ctx, |default_terminal, ctx| {
                    default_terminal.make_warp_default(ctx)
                });
            },
            move |_props, ctx| {
                let default_terminal = DefaultTerminal::handle(ctx).as_ref(ctx);
                MenuItemPropertyChanges {
                    disabled: Some(!DefaultTerminal::can_warp_become_default() || default_terminal.is_warp_default()),
                    ..Default::default()
                }
            },
            None,
        )),
        MenuItem::Custom(CustomMenuItem::new(
            "Set Up Coding Agents…",
            |ctx| ctx.dispatch_global_action("root_view:swarm_show", &Some(WorkspaceAction::SwarmSetUpAgents)),
            no_updates,
            None,
        )),
        MenuItem::Separator,
        MenuItem::Standard(StandardAction::Quit),
    ]);
    Menu::new(crate::swarm::APP_NAME, menu_items)
}

/// swarm-term: the menu bar extra: every session by host (choosing one shows
/// it), new session, open Swarm, settings and quit. It's there while windows
/// are closed, as a reminder that sessions keep running.
pub fn swarm_status_menu() -> Menu {
    let show = |title: &str, action: Option<WorkspaceAction>| {
        MenuItem::Custom(CustomMenuItem::new(
            title,
            move |ctx| ctx.dispatch_global_action("root_view:swarm_show", &action),
            no_updates,
            None,
        ))
    };
    Menu::new(
        crate::swarm::APP_NAME,
        vec![
            swarm_status_needs_you_submenu(),
            MenuItem::Separator,
            swarm_status_sessions_submenu("This Mac".to_string(), None),
            MenuItem::Custom(CustomMenuItem::new_with_submenu(
                "Remote Hosts",
                |_| (),
                |_props, _ctx| {
                    #[cfg(unix)]
                    let hosts = warp_terminal::local_tty::daemon::known_hosts();
                    #[cfg(not(unix))]
                    let hosts: Vec<String> = Vec::new();
                    MenuItemPropertyChanges {
                        disabled: Some(hosts.is_empty()),
                        submenu: Some(Some(
                            hosts.into_iter().map(|h| swarm_status_sessions_submenu(h.clone(), Some(h))).collect(),
                        )),
                        ..Default::default()
                    }
                },
                None,
                vec![],
            )),
            MenuItem::Separator,
            show("New Session", Some(WorkspaceAction::SwarmNewSession { host: None })),
            show("Open Swarm", None),
            show("Settings…", Some(WorkspaceAction::ShowSettings)),
            MenuItem::Separator,
            MenuItem::Standard(StandardAction::Quit),
        ],
    )
}

/// "Needs You (n)" ▸ the sessions whose program waits for the user, that
/// failed or lost their connection, on every host: choosing one opens it.
fn swarm_status_needs_you_submenu() -> MenuItem {
    MenuItem::Custom(CustomMenuItem::new_with_submenu(
        "Needs You",
        |_| (),
        move |_props, ctx| {
            #[cfg(unix)]
            let needing = crate::swarm::sessions::SwarmSessions::as_ref(ctx).needing_attention();
            #[cfg(not(unix))]
            let needing: Vec<(crate::swarm::ReattachTab, String)> = {
                let _ = ctx;
                Vec::new()
            };
            let count = needing.len();
            let items: Vec<MenuItem> = needing
                .into_iter()
                .map(|(tab, what)| {
                    let name = tab.title().unwrap_or_else(|| "A session".to_string());
                    let label = format!("{} — {}", crate::swarm::menu_text(&name), crate::swarm::menu_text(&what));
                    MenuItem::Custom(CustomMenuItem::new(
                        &label,
                        move |ctx| ctx.dispatch_global_action("root_view:swarm_open_session", &tab),
                        no_updates,
                        None,
                    ))
                })
                .collect();
            MenuItemPropertyChanges {
                name: Some(if count == 0 { "Nothing Needs You".to_string() } else { format!("Needs You ({count})") }),
                disabled: Some(count == 0),
                submenu: Some(Some(items)),
                ..Default::default()
            }
        },
        None,
        vec![],
    ))
}

/// `title` ▸ the sessions on `host` (`None`: this Mac), as last seen.
fn swarm_status_sessions_submenu(title: String, host: Option<String>) -> MenuItem {
    MenuItem::Custom(CustomMenuItem::new_with_submenu(
        &title,
        |_| (),
        move |_props, ctx| {
            let mut items = Vec::new();
            #[cfg(unix)]
            for session in crate::swarm::sessions::SwarmSessions::as_ref(ctx).listed_on(host.as_deref()) {
                let name = session.name.clone().unwrap_or_else(|| session.title.clone());
                let state = if !session.is_running() {
                    "exited".to_string()
                } else {
                    session.foreground.clone().unwrap_or_else(|| "idle".to_string())
                };
                let detached = session.is_running() && !warp_terminal::local_tty::daemon::is_open(session);
                let attached = if detached { " · detached" } else { "" };
                let tab = crate::swarm::ReattachTab::for_session(host.as_deref(), session);
                items.push(MenuItem::Custom(CustomMenuItem::new(
                    &format!("{name} — {state}{attached}"),
                    move |ctx| ctx.dispatch_global_action("root_view:swarm_open_session", &tab),
                    no_updates,
                    None,
                )));
            }
            if items.is_empty() {
                items.push(MenuItem::Custom(CustomMenuItem::new(
                    "No sessions",
                    |_| (),
                    |_, _| MenuItemPropertyChanges { disabled: Some(true), ..Default::default() },
                    None,
                )));
            }
            #[cfg(not(unix))]
            let _ = (&host, ctx);
            MenuItemPropertyChanges { submenu: Some(Some(items)), ..Default::default() }
        },
        None,
        vec![],
    ))
}

/// swarm-term: `item` titled `name`, whatever its updater would call it.
fn swarm_relabel(item: MenuItem, name: &'static str) -> MenuItem {
    match item {
        MenuItem::Custom(mut c) => {
            c.properties.name = name.to_string();
            let updater = c.updater;
            c.updater = Box::new(move |props, ctx| MenuItemPropertyChanges {
                name: Some(name.to_string()),
                ..updater(props, ctx)
            });
            MenuItem::Custom(c)
        }
        other => other,
    }
}

/// swarm-term: a menu item running `action` in the active window's workspace.
fn swarm_workspace_item(title: &str, action: WorkspaceAction) -> MenuItem {
    swarm_workspace_item_with_key(title, action, None)
}

/// Like `swarm_workspace_item`, with a key equivalent.
fn swarm_workspace_item_with_key(title: &str, action: WorkspaceAction, key: Option<&str>) -> MenuItem {
    MenuItem::Custom(CustomMenuItem::new(
        title,
        move |ctx| ctx.dispatch_global_action("root_view:workspace_action", &action),
        |_props, ctx| MenuItemPropertyChanges {
            disabled: Some(WindowManager::handle(ctx).as_ref(ctx).active_window().is_none()),
            ..Default::default()
        },
        key.and_then(|k| Keystroke::parse(k).ok()),
    ))
}

/// swarm-term: "New Session on" ▸ this Mac and each remembered host.
fn swarm_new_session_on_host_menu() -> MenuItem {
    MenuItem::Custom(CustomMenuItem::new_with_submenu(
        "New Session on",
        |_| (),
        |_props, ctx| {
            let has_window = WindowManager::handle(ctx).as_ref(ctx).active_window().is_some();
            #[cfg(unix)]
            let hosts = warp_terminal::local_tty::daemon::known_hosts();
            #[cfg(not(unix))]
            let hosts: Vec<String> = Vec::new();
            let mut items = vec![swarm_workspace_item("This Mac", WorkspaceAction::SwarmNewSession { host: None })];
            if !hosts.is_empty() {
                items.push(MenuItem::Separator);
            }
            items.extend(
                hosts
                    .into_iter()
                    .map(|h| swarm_workspace_item(&h.clone(), WorkspaceAction::SwarmNewSession { host: Some(h) })),
            );
            MenuItemPropertyChanges {
                submenu: Some(Some(items)),
                disabled: Some(!has_window),
                ..Default::default()
            }
        },
        None,
        vec![],
    ))
}

fn make_recent_repos_menu_items(ctx: &AppContext) -> Vec<MenuItem> {
    let recent_repos = generate_recent_repos_for_menu(ctx);

    if recent_repos.is_empty() {
        return vec![];
    }

    let home = dirs::home_dir().map(|p| p.display().to_string());

    recent_repos
        .into_iter()
        .map(|path| {
            let full_path = path.display().to_string();
            let display_path = user_friendly_path(&full_path, home.as_deref()).into_owned();

            MenuItem::Custom(CustomMenuItem::new(
                &display_path,
                move |ctx| {
                    ctx.dispatch_global_action("workspace:open_repository", &full_path);
                },
                no_updates,
                None,
            ))
        })
        .collect()
}

fn generate_recent_repos_for_menu(ctx: &AppContext) -> Vec<PathBuf> {
    PersistedWorkspace::handle(ctx)
        .as_ref(ctx)
        .workspaces()
        .sorted_by(WorkspaceMetadata::most_recently_navigated)
        .take(MAX_RECENT_REPOS_IN_MENU)
        .map(|cbm| cbm.path)
        .collect::<Vec<_>>()
}

/// \return a callback that updates a custom action based menu item based on the
/// current keybinding context:
/// 1) Whether the item should be enabled / disabled
/// 2) The current keystroke bound to the item (either the default or a custom one)
/// 3) The name of the item
///
/// This updated is called by the mac menu system before the menu is opened.
///
/// Note, that correctly disabling the key binding is important not just for limiting
/// what a user can do in a given context, but also because if the keybinding is not
/// disabled correctly, the mac menu system will capture key events when they should
/// be flowing into the underlying views (e.g. ctrl-c needs to flow directly to the
/// alt grid in emacs, whereas if our editor is active it's ok to dispatch a custom action)
fn custom_action_updater(
    action: CustomAction,
    checkmark_status: Box<CheckmarkStatusGetter>,
) -> impl Fn(&MenuItemProperties, &mut AppContext) -> MenuItemPropertyChanges + 'static {
    move |_props, ctx| {
        let mut changes = MenuItemPropertyChanges::default();
        ctx.update_custom_action_binding(action.into(), |binding| {
            changes.disabled = Some(binding.is_none());
            if let Some(binding) = binding {
                if let Some(description) = binding.description {
                    changes.name = Some(
                        description
                            .resolve(ctx, bindings::MAC_MENUS_CONTEXT)
                            .into_owned(),
                    );
                }
                changes.keystroke = Some(bindings::trigger_to_keystroke(binding.trigger));
            }
        });

        changes.checked = Some(checkmark_status(ctx));

        changes
    }
}
