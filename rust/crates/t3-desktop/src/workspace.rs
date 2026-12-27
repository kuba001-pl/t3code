//! The window's root: the pairing screen until a server is connected, then sidebar + thread.

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyView, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, StyleRefinement, Styled,
    Window, div, px,
};

use crate::attachment_view::{
    self, AttachFile, Closed, FilePreview, Lightbox, OpenAttachments, Origin, PreviewEvent,
};
use crate::composer::server_notice::ConfirmServerUpdate;
use crate::composer::{Composer, ConfirmRemoveImage};
use crate::device_float::{DeviceFloat, InsetsChanged};
use crate::i18n::t;
use crate::palette::{Palette, PaletteEvent};
use crate::prefs::dp;
use crate::prefs::ui_font;
use crate::right_panel::RightPanel;
use crate::session::{RequestThreadExit, Selection, Session, ThreadExit};
use crate::sidebar::Sidebar;
use crate::terminal::drawer::{ConfirmClose, TerminalDrawer, ToggleTerminal};
use crate::thread_details::commit::CommitDialog;
use crate::thread_details::default_branch::DefaultBranchDialog;
use crate::thread_details::publish::PublishDialog;
use crate::thread_details::script_editor::{DeleteScript, ScriptEditor};
use crate::thread_details::{Placed, Request, ThreadDetails};
use crate::thread_view::ThreadView;
use crate::ui::Tipped as _;
use crate::ui::{ButtonKind, button, icon, theme};
use crate::{
    CloseRightPanelSurface, CopyReference, NewLocalThread, NewRightPanelSurface, NewScratchThread,
    OpenFavoriteEditor, OpenSettings, PinThread, SettleThread, ToggleDiff, TogglePalette,
    ToggleRightPanel, ToggleRightPanelMaximized, ToggleSidebar, ToggleThreadDetails,
    UndoThreadAction,
};

pub mod navigation;
mod quit;

pub struct Workspace {
    pub session: Entity<Session>,
    /// Driven by the debug automation hook.
    #[cfg_attr(not(automation), allow(dead_code))]
    pub composer: Entity<Composer>,
    sidebar: AnyView,
    sidebar_entity: Entity<Sidebar>,
    thread_view: AnyView,
    thread_view_entity: Entity<ThreadView>,
    pub server_input: Entity<InputState>,
    pub pairing_input: Entity<InputState>,
    pub sidebar_open: bool,
    sidebar_slide: crate::motion::Slide<(crate::session::Page, bool)>,
    /// A drag of the sidebar rail (`SidebarRail` with `useResizeDrag`).
    sidebar_drag: Option<SidebarDrag>,
    /// The page drawn last, to act on arriving at one.
    last_page: crate::session::Page,
    /// Below 768px the sidebar is a sheet over the page (`openMobile`), closed by navigation.
    sidebar_sheet: Option<SidebarSheet>,
    pub right_panel: Entity<RightPanel>,
    device_float: Entity<DeviceFloat>,
    pub details: Entity<ThreadDetails>,
    pub terminal: Entity<TerminalDrawer>,
    /// Driven by the debug automation hook.
    #[cfg_attr(not(automation), allow(dead_code))]
    pub branch_toolbar: Entity<crate::branch_toolbar::BranchToolbar>,
    /// A destructive confirmation waiting for an answer (`ConfirmDialogHost`).
    confirm: Option<PendingConfirm>,
    pub palette: Option<Entity<Palette>>,
    /// The palette playing its close transition, gone after `palette::MOTION`.
    palette_leaving: Option<Entity<Palette>>,
    /// Where focus returns when the palette closes (`finalFocus`).
    palette_return: Option<gpui_kit::FocusHandle>,
    /// Holds focus when nothing else does: GPUI dispatches actions along the focused path, so
    /// with no focus at all the header buttons and shortcuts would reach nothing.
    focus: gpui_kit::FocusHandle,
    _palette_events: Option<gpui_kit::Subscription>,
    pub activity: Entity<crate::activity::Activity>,
    #[cfg_attr(not(automation), allow(dead_code))]
    pub notifier: Entity<crate::notify::Notifier>,
    pub announcer: Entity<crate::announce::Announcer>,
    window_title: String,
    pub toasts: Entity<crate::toast::Toasts>,
    quit: quit::QuitShortcut,
    /// The settings modal (`/settings/...`), and the one playing its close transition.
    pub settings: Option<Entity<crate::settings::SettingsView>>,
    pub usage: Option<Entity<crate::usage::UsageView>>,
    _usage_events: Option<gpui_kit::Subscription>,
    settings_leaving: Option<Entity<crate::settings::SettingsView>>,
    settings_return: Option<gpui_kit::FocusHandle>,
    _settings_events: Option<gpui_kit::Subscription>,
    /// The "Custom…" snooze dialog, and where focus returns when it closes.
    pub custom_snooze: Option<Entity<crate::custom_snooze::CustomSnooze>>,
    custom_snooze_return: Option<gpui_kit::FocusHandle>,
    _custom_snooze_events: Option<gpui_kit::Subscription>,
    /// The Issues page, made the first time it opens and kept while the app runs.
    pub issues: Option<Entity<crate::issues::IssuesView>>,
    /// The Pull requests page, likewise.
    pub pull_requests: Option<Entity<crate::pull_requests::PullRequestsView>>,
    pub workflows: Option<Entity<crate::workflows::WorkflowsView>>,
    pub theme_editor: Option<Entity<crate::theme_editor::ThemeEditor>>,
    pub guest_share: Option<Entity<crate::guest_share::GuestShareDialog>>,
    /// The thread group, move or hand-off dialog.
    thread_dialog: Option<AnyView>,
    pub lightbox: Option<Entity<Lightbox>>,
    /// A draft file's preview dialog.
    pub attachment_preview: Option<Entity<FilePreview>>,
    pub theme_add: Option<Entity<crate::theme_add::ThemeAdd>>,
    pub device_setup: Option<Entity<crate::device_setup::DeviceSetup>>,
    voice: Entity<crate::voice::Voice>,
    /// Names the draft that is dictated to while another one shows.
    voice_indicator: Entity<crate::voice::ui::Indicator>,
    voice_setup: Entity<crate::voice::setup_dialog::SetupDialog>,
    link_menu: Entity<crate::link_menu::LinkMenu>,
    _voice_keys: gpui_kit::Subscription,
    /// The sidebar was open when Workflows collapsed it.
    sidebar_before_workflows: bool,
    /// The first-run Welcome page (`/welcome`), over the whole window while it shows.
    pub welcome: Entity<crate::welcome::WelcomeView>,
    pub welcome_open: bool,
    /// `FirstRunGate` decided for this connection.
    first_run_decided: bool,
}

type ConfirmAction = dyn Fn(&mut Workspace, &mut Window, &mut Context<Workspace>);

struct PendingConfirm {
    dialog: crate::dialog::Confirm,
    on_confirm: Box<ConfirmAction>,
    focus: crate::dialog::ConfirmFocus,
    /// What had focus before the dialog took it (Base UI returns focus there on close).
    restore: Option<gpui_kit::FocusHandle>,
}

impl Workspace {
    /// A layer over the chat that keeps its keys.
    fn is_covered(&self) -> bool {
        self.palette.is_some()
            || self.settings.is_some()
            || self.usage.is_some()
            || self.lightbox.is_some()
            || self.thread_dialog.is_some()
            || self.custom_snooze.is_some()
            || self.guest_share.is_some()
            || self.theme_editor.is_some()
            || self.theme_add.is_some()
            || self.device_setup.is_some()
            || self.attachment_preview.is_some()
            || self.confirm.is_some()
    }

    /// Ends a dictation that lasts as long as its shortcut is held.
    fn dictation_released(
        &self,
        key: Option<&str>,
        held: gpui_kit::Modifiers,
        cx: &mut Context<Self>,
    ) {
        if self.voice.read(cx).is_held()
            && crate::voice::ui::shortcut(cx)
                .is_none_or(|spec| crate::keybindings::lets_go(&spec, key, held))
        {
            self.voice.update(cx, crate::voice::Voice::chord_released);
        }
    }

    /// The shortcuts of the composer and of the strip under a draft's composer.
    fn run_composer_command(&mut self, command: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_covered() || self.session.read(cx).page != crate::session::Page::Chat {
            return;
        }
        let answered = self
            .composer
            .update(cx, |composer, cx| composer.run_command(command, window, cx));
        if answered || !self.composer.read(cx).shows_strip(cx) {
            return;
        }
        self.composer.update(cx, Composer::leave_picker);
        self.branch_toolbar.update(cx, |strip, cx| match command {
            "composer.host" => strip.toggle_run_on(window, cx),
            "composer.workspace" if strip.offers_workspaces(cx) => strip.toggle_menu(window, cx),
            "composer.previousWorktree" => {
                if strip.use_previous_worktree(cx) {
                    let composer = self.composer.clone();
                    window.defer(cx, move |window, cx| {
                        composer.update(cx, |composer, cx| composer.focus(window, cx));
                    });
                }
            }
            "composer.branch" if strip.offers_branches(cx) => {
                strip.toggle_picker(false, window, cx);
            }
            _ => {}
        });
    }

    /// A key nothing else took: Escape closes the find bar, then stops the turn; text starts the
    /// prompt when the focus is on nothing that takes it.
    fn unclaimed_key(
        &mut self,
        event: &gpui_kit::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stack = window.context_stack();
        let within = |name: &str| stack.iter().any(|context| context.contains(name));
        let chat = self.session.read(cx).page == crate::session::Page::Chat;
        if self.is_covered() || within("Terminal") || !chat {
            return;
        }
        let keys = &event.keystroke;
        if keys.key == "escape" && !keys.modifiers.modified() {
            let find = self.thread_view_entity.read(cx).find.clone();
            let found = find.update(cx, |find, cx| {
                let open = find.is_open();
                if open {
                    find.close(cx);
                }
                open
            });
            let stops = !found
                && (!within("Input")
                    || self
                        .composer
                        .update(cx, |composer, cx| composer.is_empty_and_focused(window, cx)))
                && crate::keybindings::is_bound("thread.stop", "escape", cx);
            if stops {
                self.session.update(cx, Session::interrupt);
            }
            if found || stops {
                cx.stop_propagation();
            }
            return;
        }
        let idle = self.focus.is_focused(window)
            || stack
                .last()
                .is_some_and(|context| context.contains("TextView"));
        let taken = idle
            && !event.is_held
            && self
                .composer
                .update(cx, |composer, cx| composer.take_key(event, window, cx));
        if taken {
            cx.stop_propagation();
        }
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let session = cx.new(Session::new);
        cx.set_global(crate::session::SessionHandle(session.clone()));
        let voice = crate::voice::init(&session, cx);
        crate::read_aloud::init(cx);
        let here = cx.weak_entity();
        voice.update(cx, |voice, _| {
            voice.covered = Some(std::rc::Rc::new(move |cx| {
                here.upgrade()
                    .is_some_and(|here| here.read(cx).is_covered())
            }));
        });
        // Before the composer's own look at the keys.
        let voice_keys = crate::voice::watch_keys(cx);
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.voice.update(cx, crate::voice::Voice::chord_released);
            }
        })
        .detach();
        let voice_indicator = cx.new(|cx| crate::voice::ui::Indicator::new(voice.clone(), cx));
        let voice_setup =
            cx.new(|cx| crate::voice::setup_dialog::SetupDialog::new(voice.clone(), window, cx));
        let link_menu = cx.new(|cx| crate::link_menu::LinkMenu::new(session.clone(), window, cx));
        cx.subscribe(&link_menu, |this, _, event, cx| {
            this.right_panel.update(cx, |panel, cx| match event {
                crate::link_menu::Request::TurnFile { run, path } => {
                    panel.open(crate::right_panel::Surface::Diff, cx);
                    let diff = panel.diff.clone();
                    diff.update(cx, |diff, cx| diff.select_file(run, path, cx));
                }
                crate::link_menu::Request::Download(path) => {
                    panel.files.update(cx, |files, cx| files.download(path, cx));
                }
            });
        })
        .detach();
        crate::update_everything::start(&session, cx);
        let composer = cx.new(|cx| Composer::new(session.clone(), window, cx));
        let sidebar = cx.new(|cx| Sidebar::new(session.clone(), window, cx));
        let branch_toolbar = cx.new(|cx| {
            crate::branch_toolbar::BranchToolbar::new(
                session.clone(),
                composer.downgrade(),
                window,
                cx,
            )
        });
        composer.update(cx, |composer, cx| {
            composer.context_strip = Some(branch_toolbar.clone().into());
            composer.follow_toolbar(&branch_toolbar, cx);
        });
        let thread_view = cx.new(|cx| {
            let mut view = ThreadView::new(session.clone(), composer.clone(), cx);
            view.header =
                Some(cx.new(|cx| crate::chat_header::ChatHeader::new(session.clone(), cx)));
            view
        });
        let terminal = cx.new(|cx| TerminalDrawer::new(session.clone(), cx));
        let right_panel =
            cx.new(|cx| RightPanel::new(session.clone(), terminal.clone(), window, cx));
        cx.observe(&right_panel, |this, panel, cx| {
            let open = panel.read(cx).holds_controls(cx);
            this.thread_view_entity.update(cx, |view, cx| {
                if view.right_panel_open != open {
                    view.right_panel_open = open;
                    cx.notify();
                }
            });
            cx.notify();
        })
        .detach();
        if let Some(updates) = crate::app_update::of(cx) {
            use crate::app_update::ConfirmRestart;
            cx.subscribe_in(
                &updates,
                window,
                |this, updates, _: &ConfirmRestart, window, cx| {
                    let dialog = updates.read(cx).restart_dialog();
                    let updates = updates.clone();
                    let on_confirm: Box<ConfirmAction> = Box::new(move |_, _, cx| {
                        updates.update(cx, crate::app_update::AppUpdate::confirmed);
                    });
                    this.ask(PendingConfirmArgs { dialog, on_confirm }, window, cx);
                    if let Some(pending) = &this.confirm {
                        window.focus(&pending.focus.confirm, cx);
                    }
                },
            )
            .detach();
        }
        cx.subscribe_in(&right_panel, window, |this, _, event, window, cx| {
            use crate::right_panel::RightPanelEvent;
            match event {
                RightPanelEvent::SetupDevices => this.open_device_setup(window, cx),
                RightPanelEvent::AddToChat(reference) => {
                    this.composer.update(cx, |composer, cx| {
                        composer.insert_at_end(&format!("{reference} "), window, cx);
                    });
                }
                RightPanelEvent::FloatDevice { .. } => {}
                RightPanelEvent::LinkPullRequest(thread) => {
                    this.link_pull_request(thread.clone(), window, cx);
                }
            }
        })
        .detach();
        let device_float = cx.new(|cx| DeviceFloat::new(session.clone(), right_panel.clone(), cx));
        cx.subscribe(&device_float, |this, _, event: &InsetsChanged, cx| {
            this.thread_view_entity
                .update(cx, |view, cx| view.set_insets(event.0, cx));
            this.details
                .update(cx, |details, cx| details.set_obstacle(event.1, cx));
        })
        .detach();
        cx.subscribe(
            &thread_view,
            |this, view, _: &crate::thread_view::ComposerResized, cx| {
                let height = view.read(cx).composer_height.get();
                this.device_float
                    .update(cx, |float, cx| float.set_composer_height(height, cx));
            },
        )
        .detach();
        cx.subscribe(
            &branch_toolbar,
            |this, _, event: &crate::branch_toolbar::OpenIssue, cx| {
                this.right_panel
                    .update(cx, |panel, cx| panel.open_issue(&event.0, cx));
            },
        )
        .detach();
        cx.observe_in(&branch_toolbar, window, |this, toolbar, window, cx| {
            let is_repo = toolbar.read(cx).known_repo();
            this.right_panel
                .update(cx, |panel, cx| panel.set_is_repo(is_repo, window, cx));
        })
        .detach();
        let details = cx.new(|cx| ThreadDetails::new(session.clone(), branch_toolbar.clone(), cx));
        let over = details.read(cx).over_toggle.clone();
        thread_view.update(cx, |view, _| view.over_details_toggle = over);
        cx.subscribe(&details, |this, _, event: &Placed, cx| {
            this.device_float
                .update(cx, |float, cx| float.set_card(event.0, cx));
        })
        .detach();
        // What had the focus is gone; without it no key would reach the shortcuts.
        cx.on_focus_lost(window, |this, window, cx| {
            if !this.is_covered() {
                window.focus(&this.focus, cx);
            }
        })
        .detach();
        let find = thread_view.read(cx).find.clone();
        cx.subscribe(&find, |this, find, _: &crate::find::FindChanged, cx| {
            let above = if find.read(cx).is_open() {
                crate::find::RESERVED
            } else {
                0.
            };
            this.details
                .update(cx, |details, cx| details.set_above(above, cx));
        })
        .detach();
        cx.observe(&details, |this, details, cx| {
            let open = details.update(cx, |details, cx| details.is_open(cx));
            this.thread_view_entity.update(cx, |view, cx| {
                if view.details_open != open {
                    view.details_open = open;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.subscribe_in(&details, window, |this, _, event: &Request, window, cx| {
            this.details_request(event, window, cx);
        })
        .detach();
        let server_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("http://127.0.0.1:3773"));
        let pairing_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t("Paste a one-time token or pairing secret"))
        });
        cx.subscribe_in(
            &terminal,
            window,
            |this, _, event: &ConfirmClose, window, cx| {
                let thread_id = event.thread_id.clone();
                let target = event.target.clone();
                // `confirmTerminalClose` defaults on.
                if crate::settings::store::client_value("confirmTerminalClose", cx)
                    == serde_json::Value::Bool(false)
                {
                    this.terminal.update(cx, |drawer, cx| {
                        drawer.close_target(&thread_id, &target, window, cx);
                    });
                    return;
                }
                this.ask(
                    PendingConfirmArgs {
                        dialog: terminal_close_dialog(&event.labels),
                        on_confirm: Box::new(move |this, window, cx| {
                            this.terminal.update(cx, |drawer, cx| {
                                drawer.close_target(&thread_id, &target, window, cx);
                            });
                        }),
                    },
                    window,
                    cx,
                );
            },
        )
        .detach();
        cx.subscribe_in(
            &terminal,
            window,
            |this, _, event: &crate::terminal::drawer::AddTerminalContext, window, cx| {
                this.composer.update(cx, |composer, cx| {
                    composer.add_terminal_context(event, window, cx);
                });
            },
        )
        .detach();
        let files = right_panel.read(cx).files.clone();
        cx.subscribe_in(
            &files,
            window,
            |this, _, event: &crate::files::FilesEvent, window, cx| {
                if let crate::files::FilesEvent::AddToChat(mention) = event {
                    this.composer.update(cx, |composer, cx| {
                        composer.insert_at_end(&format!("{mention} "), window, cx);
                    });
                }
            },
        )
        .detach();
        cx.observe(&terminal, |this, terminal, cx| {
            let open = terminal.read(cx).is_open(cx);
            let available = terminal.read(cx).available(cx);
            this.thread_view_entity.update(cx, |view, cx| {
                if view.terminal_open != open || view.terminal_available != available {
                    view.terminal_open = open;
                    view.terminal_available = available;
                    cx.notify();
                }
            });
            this.right_panel.update(cx, |panel, cx| {
                if panel.terminal_open != open || panel.terminal_available != available {
                    panel.terminal_open = open;
                    panel.terminal_available = available;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.observe(&session, |this, _, cx| {
            this.check_first_run(cx);
            cx.notify();
        })
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, _: &crate::session::SelectionChanged, window, cx| {
                this.close_sidebar_sheet(window, cx);
                // `useFocusComposerOnThreadOpen`.
                this.composer
                    .update(cx, |composer, cx| composer.focus(window, cx));
            },
        )
        .detach();
        let welcome = cx.new(|cx| crate::welcome::WelcomeView::new(session.clone(), cx));
        cx.subscribe_in(
            &welcome,
            window,
            |this, _, event: &crate::welcome::WelcomeEvent, window, cx| match event {
                crate::welcome::WelcomeEvent::Done(landing) => {
                    crate::welcome::complete_onboarding(cx);
                    this.welcome_open = false;
                    if let Some((server, project)) = landing.clone() {
                        this.session.update(cx, |session, cx| {
                            session.start_draft_on(server, project, cx);
                        });
                    }
                    cx.notify();
                }
                crate::welcome::WelcomeEvent::OpenSettings(path) => {
                    this.open_settings(path, window, cx);
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, _: &crate::session::OpenAddProject, window, cx| {
                // `openCommandPalette({ open: "add-project" })`.
                if this.palette.is_none() {
                    this.toggle_palette(window, cx);
                }
                if let Some(palette) = this.palette.clone() {
                    palette.update(cx, |palette, cx| palette.open_add_project(window, cx));
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::session::OpenSettings, window, cx| {
                this.open_settings(event.0, window, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::session::OpenProvider, window, cx| {
                this.open_settings("/settings/providers", window, cx);
                if let Some(settings) = &this.settings {
                    let provider = event.0.clone();
                    settings.update(cx, |settings, cx| {
                        settings.selected_provider = Some(provider);
                        cx.notify();
                    });
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::session::OpenProjectSettings, window, cx| {
                this.open_settings("/settings/projects", window, cx);
                if let Some(settings) = &this.settings {
                    settings.update(cx, |settings, cx| {
                        settings.selected_project = Some(event.0.clone());
                        settings.checkout = None;
                        cx.notify();
                    });
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, _: &crate::session::OpenUsage, window, cx| this.open_usage(window, cx),
        )
        .detach();
        cx.subscribe(
            &session,
            |this, session, event: &crate::session::OpenPullRequest, cx| {
                let project = session
                    .read(cx)
                    .shell
                    .threads
                    .get(&event.thread_id)
                    .map(|thread| thread.project_id.clone());
                let reference = project
                    .and_then(|project| crate::pr_detail::PrRef::from_url(&project, &event.url));
                let Some(reference) = reference else {
                    cx.open_url(&event.url);
                    return;
                };
                let thread_id = event.thread_id.clone();
                session.update(cx, |session, cx| session.select_thread(thread_id, cx));
                this.right_panel
                    .update(cx, |panel, cx| panel.open_pull_request(&reference, cx));
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, session, event: &crate::session::OpenTerminal, window, cx| {
                let thread = event.thread.clone();
                session.update(cx, |session, cx| session.select_thread(thread, cx));
                let panel = this
                    .terminal
                    .read(cx)
                    .panel_of(&event.thread, &event.terminal);
                if let Some(surface) = panel {
                    this.right_panel.update(cx, |panel, cx| {
                        panel.open(crate::right_panel::Surface::Terminal(surface), cx);
                    });
                } else {
                    this.terminal.update(cx, |drawer, cx| {
                        drawer.reveal(&event.terminal, window, cx);
                    });
                }
            },
        )
        .detach();
        cx.subscribe(
            &session,
            |this, session, event: &crate::session::OpenLinkedItems, cx| {
                let thread_id = event.0.clone();
                session.update(cx, |session, cx| session.select_thread(thread_id, cx));
                this.right_panel.update(cx, |panel, cx| {
                    panel.open(crate::right_panel::Surface::LinkedItems, cx);
                });
            },
        )
        .detach();
        cx.subscribe(
            &session,
            |this, _, event: &crate::file_link::OpenFileLink, cx| {
                this.right_panel.update(cx, |panel, cx| {
                    panel.open_file(&event.path, false, cx);
                    panel.files.update(cx, |files, cx| {
                        files.reveal_line(event.path.clone(), event.line, cx);
                    });
                });
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, crate::update_everything::OpenUpdates(track), window, cx| {
                this.show_thread_dialog(window, cx, |session, window, cx| {
                    crate::update_everything::UpdatesDialog::new(session, *track, window, cx)
                });
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::mcp_sign_in::RequestSignIn, window, cx| {
                this.show_thread_dialog(window, cx, |session, window, cx| {
                    crate::mcp_sign_in::SignInDialog::new(session, event, window, cx)
                });
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::worktree_setup::OpenSetupTerminal, window, cx| {
                this.terminal
                    .update(cx, |drawer, cx| drawer.reveal(&event.0, window, cx));
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::session::tasks::OpenAutomation, window, cx| {
                let task = this.session.read(cx).task(&event.0).cloned();
                this.open_automation(task, window, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, _: &crate::session::OpenWorkflowRuns, window, cx| {
                if let Some(view) = &this.workflows {
                    view.update(cx, |view, cx| {
                        view.go(crate::workflows::Place::Runs, window, cx);
                    });
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::session::OpenWorkflowRun, window, cx| {
                if this.workflows.is_none() {
                    this.workflows = Some(this.make_workflows(window, cx));
                }
                if let Some(view) = &this.workflows {
                    view.update(cx, |view, cx| {
                        view.open_run_on(event.0, event.1.clone(), cx);
                    });
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::session::RequestCustomSnooze, window, cx| {
                this.open_custom_snooze(event.0.clone(), window, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::session::RequestGuestShare, window, cx| {
                this.open_guest_share(event.0.clone(), window, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::session::RequestThreadGroup, window, cx| {
                let request = event.0.clone();
                this.show_thread_dialog(window, cx, |session, window, cx| {
                    crate::thread_groups::GroupDialog::new(session, request, window, cx)
                });
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, request: &crate::plan_card::RequestSavePlan, window, cx| {
                let request = request.clone();
                this.show_thread_dialog(window, cx, |session, window, cx| {
                    crate::plan_card::SaveDialog::new(session, request, window, cx)
                });
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, _: &crate::thread_end::ShowBackgroundWork, window, cx| {
                this.show_thread_dialog(window, cx, |session, _, cx| {
                    crate::thread_end::WorkDialog::new(session, cx)
                });
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::session::RequestThreadMove, window, cx| {
                let thread = event.thread.clone();
                if let crate::session::Whereto::Folder(kind) = event.to {
                    if this.palette.is_none() {
                        this.toggle_palette(window, cx);
                    }
                    if let Some(palette) = this.palette.clone() {
                        palette.update(cx, |palette, cx| {
                            palette.choose_folder(thread, kind, window, cx);
                        });
                    }
                    return;
                }
                let to = event.to.clone();
                this.show_thread_dialog(window, cx, |session, window, cx| {
                    crate::thread_move::MoveDialog::new(session, thread, to, window, cx)
                });
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::session::FindInOpenThread, window, cx| {
                this.thread_view_entity
                    .update(cx, |view, cx| view.find_at(&event.0, window, cx));
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::session::RequestThreadHandoff, window, cx| {
                let thread = event.0.clone();
                this.show_thread_dialog(window, cx, |session, window, cx| {
                    crate::thread_move::HandoffDialog::new(session, thread, window, cx)
                });
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, session, event: &crate::session::RequestAddToMachine, window, cx| {
                let projects = &session.read(cx).shell.projects;
                let Some(project) = projects.iter().find(|p| p.id == event.project).cloned() else {
                    return;
                };
                let target = event.target;
                this.show_thread_dialog(window, cx, |session, window, cx| {
                    crate::add_to_machine::AddToMachineDialog::new(
                        session, project, target, window, cx,
                    )
                });
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &RequestThreadExit, window, cx| {
                this.exit_threads(event, window, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &OpenAttachments, window, cx| {
                this.open_attachments(event, window, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, file: &AttachFile, window, cx| {
                this.composer.update(cx, |composer, cx| {
                    composer.attach_bytes(file, window, cx);
                });
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, session, event: &ConfirmServerUpdate, window, cx| {
                let (session, keys) = (session.clone(), event.keys.clone());
                let single = event.single;
                let (title, text) = crate::i18n::question(&event.question);
                this.ask(
                    PendingConfirmArgs {
                        dialog: crate::dialog::Confirm {
                            title: title.into(),
                            description: Some(text.into()),
                            ..Default::default()
                        },
                        on_confirm: Box::new(move |_, _, cx| {
                            session.update(cx, |session, cx| {
                                for key in keys.iter().copied() {
                                    session.update_server(key, single, cx);
                                }
                            });
                        }),
                    },
                    window,
                    cx,
                );
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &ConfirmRemoveImage, window, cx| {
                let (composer, id) = (event.composer.clone(), event.id.clone());
                let (title, text) = crate::i18n::question(&tr!(
                    "Remove {name} from the message?\nIt is referenced in your text; removing it also removes every reference.",
                    name = event.name
                ));
                this.ask(
                    PendingConfirmArgs {
                        dialog: crate::dialog::Confirm {
                            title: title.into(),
                            description: Some(text.into()),
                            ..Default::default()
                        },
                        on_confirm: Box::new(move |_, window, cx| {
                            composer.update(cx, |composer, cx| {
                                composer.drop_attachment(&id, window, cx);
                            });
                        }),
                    },
                    window,
                    cx,
                );
            },
        )
        .detach();
        cx.subscribe_in(
            &session,
            window,
            |this, _, event: &crate::session::rewind::AskRewind, window, cx| {
                let rewind = |restore_files: bool| {
                    let (session, target) = (event.session.clone(), event.target.clone());
                    move |cx: &mut gpui_kit::App| {
                        session.update(cx, |session, cx| {
                            session.rewind(target.clone(), restore_files, cx);
                        });
                    }
                };
                let keep = rewind(false);
                this.ask(
                    PendingConfirmArgs {
                        dialog: crate::dialog::Confirm {
                            title: t("Edit from here?").into(),
                            description: Some(
                                t("Rewind chat to before this message. Your prompt and attachments return to the composer. “Revert files too” also undoes your own edits.")
                                    .into(),
                            ),
                            action: Some(crate::dialog::Action {
                                label: t("Revert and keep changes"),
                                destructive: false,
                                small: false,
                            }),
                            other: Some(crate::dialog::Other {
                                label: t("Revert files too"),
                                disabled: !event.files,
                                run: std::rc::Rc::new(rewind(true)),
                            }),
                        },
                        on_confirm: Box::new(move |_, _, cx| keep(cx)),
                    },
                    window,
                    cx,
                );
            },
        )
        .detach();
        let activity = cx.new(|cx| crate::activity::Activity::new(session.clone(), window, cx));
        let notifier = cx.new(|cx| crate::notify::Notifier::new(session.clone(), window, cx));
        let announcer = crate::announce::Announcer::new(session.clone(), cx);
        cx.observe_in(&session, window, |this, _, window, cx| {
            this.name_window(window, cx);
        })
        .detach();
        cx.observe_global_in::<crate::settings::store::ClientSettings>(window, Self::name_window)
            .detach();
        let toasts = crate::toast::stack(cx);
        // `readInitialThreadSidebarWidth`: a stored width, at least 13rem.
        if let Some(width) = crate::settings::store::client_value("threadSidebarWidth", cx).as_f64()
        {
            crate::theme::set_sidebar_preferred_width(
                (width as f32).max(crate::theme::sidebar_min_width()),
            );
        }
        Self {
            focus: cx.focus_handle(),
            session,
            composer,
            sidebar: AnyView::from(sidebar.clone()),
            sidebar_entity: sidebar,
            thread_view: AnyView::from(thread_view.clone()),
            thread_view_entity: thread_view,
            server_input,
            pairing_input,
            sidebar_open: crate::settings::store::client_value(SIDEBAR_OPEN_KEY, cx) != false,
            sidebar_slide: crate::motion::Slide::default(),
            sidebar_drag: None,
            last_page: crate::session::Page::Chat,
            sidebar_sheet: None,
            right_panel,
            device_float,
            details,
            terminal,
            branch_toolbar,
            confirm: None,
            palette: None,
            palette_leaving: None,
            palette_return: None,
            _palette_events: None,
            activity,
            notifier,
            announcer,
            window_title: String::new(),
            toasts,
            quit: quit::QuitShortcut::default(),
            settings: None,
            usage: None,
            _usage_events: None,
            settings_leaving: None,
            settings_return: None,
            _settings_events: None,
            custom_snooze: None,
            custom_snooze_return: None,
            _custom_snooze_events: None,
            guest_share: None,
            thread_dialog: None,
            lightbox: None,
            attachment_preview: None,
            theme_add: None,
            device_setup: None,
            voice,
            voice_indicator,
            voice_setup,
            link_menu,
            _voice_keys: voice_keys,
            theme_editor: None,
            issues: None,
            pull_requests: None,
            workflows: None,
            sidebar_before_workflows: false,
            welcome,
            welcome_open: false,
            first_run_decided: false,
        }
    }

    /// Opens the custom snooze dialog (`requestCustomSnooze`) for a thread.
    pub fn open_custom_snooze(
        &mut self,
        threads: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::custom_snooze::{CustomSnooze, CustomSnoozeEvent};
        if self.palette.is_some() {
            self.close_palette(false, window, cx);
        }
        if self.custom_snooze.is_none() {
            self.custom_snooze_return = window.focused(cx);
        }
        let dialog = cx.new(|cx| CustomSnooze::new(threads, window, cx));
        self._custom_snooze_events = Some(cx.subscribe_in(
            &dialog,
            window,
            |this, _, event: &CustomSnoozeEvent, window, cx| match event {
                CustomSnoozeEvent::Close => this.close_custom_snooze(window, cx),
                CustomSnoozeEvent::Snooze(threads, until) => {
                    let (threads, until) = (threads.clone(), until.clone());
                    this.close_custom_snooze(window, cx);
                    this.session
                        .update(cx, |session, cx| session.snooze_all(threads, &until, cx));
                }
                CustomSnoozeEvent::EditOptions => {
                    this.close_custom_snooze(window, cx);
                    this.open_settings("/settings/threads", window, cx);
                }
            },
        ));
        self.custom_snooze = Some(dialog);
        cx.notify();
    }

    /// `ThemeEditorHost`: the editor over the app, which wears its draft until it closes.
    pub fn open_theme_editor(
        &mut self,
        session: crate::theme_editor::Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::theme_editor::{ThemeEditor, ThemeEditorEvent};
        if self.theme_editor.is_some() {
            crate::set_appearance_mode(crate::appearance_mode(cx), cx);
        }
        let restore = window.focused(cx);
        let editor = cx.new(|cx| ThemeEditor::new(session, window, cx));
        cx.subscribe_in(
            &editor,
            window,
            move |this, _, event: &ThemeEditorEvent, window, cx| {
                this.theme_editor = None;
                if let ThemeEditorEvent::Saved { id, activate: true } = event {
                    crate::settings::set_halves(Some(id.clone()), Some(id.clone()), cx);
                }
                crate::set_appearance_mode(crate::appearance_mode(cx), cx);
                if let Some(handle) = &restore {
                    window.focus(handle, cx);
                }
                cx.notify();
            },
        )
        .detach();
        self.theme_editor = Some(editor);
        cx.notify();
    }

    /// `toggleThemeEditorForTheme`: a new theme from the one in use.
    fn toggle_theme_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.theme_editor.take().is_some() {
            crate::set_appearance_mode(crate::appearance_mode(cx), cx);
            cx.notify();
            return;
        }
        let shown = theme(cx).appearance;
        let session = crate::theme_editor::Session {
            seed: crate::theme_half(shown, cx),
            ..Default::default()
        };
        self.open_theme_editor(session, window, cx);
    }

    /// Opens "Set up devices"; finishing it opens the Device panel.
    pub fn open_device_setup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::device_setup::{DeviceSetup, DeviceSetupEvent};
        use crate::right_panel::Surface;
        if self.device_setup.is_some() {
            return;
        }
        let restore = window.focused(cx);
        let panel = self.right_panel.read(cx).device.clone();
        let session = self.session.clone();
        let dialog = cx.new(|cx| DeviceSetup::new(session, panel.clone(), window, cx));
        cx.subscribe_in(&dialog, window, move |this, _, event, window, cx| {
            this.device_setup = None;
            panel.update(cx, |panel, cx| panel.set_setup(false, cx));
            this.right_panel.update(cx, |right, cx| match event {
                DeviceSetupEvent::Complete => right.open(Surface::Device, cx),
                // `onDismissSetup`: a surface that cannot show goes with the dialog.
                DeviceSetupEvent::Close if right.device.read(cx).surface => {
                    right.close_surfaces(vec![Surface::Device], cx);
                }
                DeviceSetupEvent::Close => {}
            });
            if let Some(handle) = &restore {
                window.focus(handle, cx);
            }
            cx.notify();
        })
        .detach();
        self.device_setup = Some(dialog);
        cx.notify();
    }

    /// Opens "Add a theme".
    pub fn open_theme_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::theme_add::{ThemeAdd, ThemeAddEvent};
        let restore = window.focused(cx);
        let dialog = cx.new(|cx| ThemeAdd::new(window, cx));
        cx.subscribe_in(
            &dialog,
            window,
            move |this, _, ThemeAddEvent::Close, window, cx| {
                this.theme_add = None;
                if let Some(handle) = &restore {
                    window.focus(handle, cx);
                }
                cx.notify();
            },
        )
        .detach();
        self.theme_add = Some(dialog);
        cx.notify();
    }

    /// Images open in the lightbox, a draft's file in a dialog and a sent one in the right panel.
    fn open_attachments(
        &mut self,
        event: &OpenAttachments,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = event.items.get(event.index) else {
            return;
        };
        let restore = window.focused(cx);
        if item.image {
            let lightbox = cx.new(|cx| Lightbox::new(event, window, cx));
            cx.subscribe_in(&lightbox, window, move |this, _, _: &Closed, window, cx| {
                this.lightbox = None;
                if let Some(handle) = &restore {
                    window.focus(handle, cx);
                }
                cx.notify();
            })
            .detach();
            self.lightbox = Some(lightbox);
        } else if matches!(item.origin, Origin::Sent(_)) {
            let item = item.clone();
            self.right_panel
                .update(cx, |panel, cx| panel.open_attachment(item, cx));
        } else {
            let item = item.clone();
            let preview = cx.new(|cx| FilePreview::new(item, cx));
            window.focus(&gpui_kit::Focusable::focus_handle(preview.read(cx), cx), cx);
            cx.subscribe_in(
                &preview,
                window,
                move |this, _, event: &PreviewEvent, window, cx| {
                    this.attachment_preview = None;
                    if let Some(handle) = &restore {
                        window.focus(handle, cx);
                    }
                    if let PreviewEvent::Remove(id) = event {
                        this.composer.update(cx, |composer, cx| {
                            composer.drop_attachment(id, window, cx);
                        });
                    }
                    cx.notify();
                },
            )
            .detach();
            self.attachment_preview = Some(preview);
        }
        cx.notify();
    }

    /// Opens "Share with guest" for a thread.
    pub fn open_guest_share(
        &mut self,
        thread_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::guest_share::GuestShareDialog;
        if self.palette.is_some() {
            self.close_palette(false, window, cx);
        }
        let restore = window.focused(cx);
        let session = self.session.clone();
        let dialog = cx.new(|cx| GuestShareDialog::new(session, thread_id, window, cx));
        cx.subscribe_in(
            &dialog,
            window,
            move |this, _, crate::dialog::Dismissed, window, cx| {
                this.guest_share = None;
                if let Some(handle) = &restore {
                    window.focus(handle, cx);
                }
                cx.notify();
            },
        )
        .detach();
        self.guest_share = Some(dialog);
        cx.notify();
    }

    fn link_pull_request(
        &mut self,
        thread: t3_client::t3_protocol::common::ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_thread_dialog(window, cx, |session, window, cx| {
            crate::linked_items::LinkDialog::new(session, thread, window, cx)
        });
    }

    fn show_thread_dialog<D: Render + gpui_kit::EventEmitter<crate::dialog::Dismissed>>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        build: impl FnOnce(Entity<Session>, &mut Window, &mut Context<D>) -> D,
    ) -> Entity<D> {
        if self.palette.is_some() {
            self.close_palette(false, window, cx);
        }
        let restore = window.focused(cx);
        let session = self.session.clone();
        let dialog = cx.new(|cx| build(session, window, cx));
        cx.subscribe_in(
            &dialog,
            window,
            move |this, _, crate::dialog::Dismissed, window, cx| {
                this.thread_dialog = None;
                if let Some(handle) = &restore {
                    window.focus(handle, cx);
                }
                cx.notify();
            },
        )
        .detach();
        self.thread_dialog = Some(dialog.clone().into());
        cx.notify();
        dialog
    }

    /// What the details card asks of the rest of the window.
    fn details_request(&mut self, event: &Request, window: &mut Window, cx: &mut Context<Self>) {
        let details = self.details.clone();
        match event {
            Request::Commit(folder) => {
                let folder = folder.clone();
                self.show_thread_dialog(window, cx, |session, window, cx| {
                    CommitDialog::new(session, details, folder, window, cx)
                });
            }
            Request::Publish(folder) => {
                let folder = folder.clone();
                self.show_thread_dialog(window, cx, |session, window, cx| {
                    PublishDialog::new(session, folder, window, cx)
                });
            }
            Request::DefaultBranch(pending) => {
                let pending = pending.clone();
                self.show_thread_dialog(window, cx, |_, window, cx| {
                    DefaultBranchDialog::new(details, pending, window, cx)
                });
            }
            Request::Diff => self.right_panel.update(cx, RightPanel::toggle_diff),
            Request::Usage => self.open_usage(window, cx),
            Request::UsageAccess(prompt) => {
                let prompt = prompt.clone();
                self.show_thread_dialog(window, cx, |session, window, cx| {
                    crate::usage::access::Question::dialog(session, prompt, window, cx)
                });
            }
            Request::Script(script) => self.edit_script(script.as_ref(), window, cx),
            Request::RunScript(script) => self
                .terminal
                .update(cx, |drawer, cx| drawer.run_script(script, window, cx)),
            Request::Merge(merge) => {
                let method = merge.method.as_deref().unwrap_or("merge");
                let dialog = crate::dialog::Confirm {
                    title: tr!("Merge pull request?", term = merge.terms.term).into(),
                    description: Some(
                        tr!(
                            "This merges #{number} using merge.",
                            number = merge.reference.number,
                            method
                        )
                        .into(),
                    ),
                    action: Some(crate::dialog::Action {
                        label: t("Merge"),
                        destructive: false,
                        small: true,
                    }),
                    ..Default::default()
                };
                let merge = merge.clone();
                let on_confirm: Box<ConfirmAction> = Box::new(move |this, _, cx| {
                    this.details
                        .update(cx, |details, cx| details.merge(&merge, cx));
                });
                self.ask(PendingConfirmArgs { dialog, on_confirm }, window, cx);
            }
            Request::OpenPr(reference) => self
                .right_panel
                .update(cx, |panel, cx| panel.open_pull_request(reference, cx)),
            Request::Issue(issue) if self.session.read(cx).supports("issues") => self
                .right_panel
                .update(cx, |panel, cx| panel.open_issue(issue, cx)),
            Request::Issue(issue) => cx.open_url(issue["url"].as_str().unwrap_or_default()),
            Request::OpenThread(thread, intent) => {
                let event = crate::subagents::OpenSubagent {
                    thread: thread.clone(),
                    intent: *intent,
                };
                self.right_panel
                    .update(cx, |panel, cx| panel.open_subagent(&event, cx));
            }
            Request::Subagents => self.right_panel.update(cx, |panel, cx| {
                panel.open(crate::right_panel::Surface::Subagents, cx);
            }),
            Request::Automations(task) => self.open_automation(task.clone(), window, cx),
        }
    }

    fn open_automation(
        &mut self,
        task: Option<serde_json::Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_settings("/settings/scheduled-tasks", window, cx);
        if let (Some(task), Some(settings)) = (task, self.settings.clone()) {
            settings.update(cx, |settings, cx| {
                crate::settings::pages::scheduled_tasks::edit(settings, task, cx);
            });
        }
    }

    fn edit_script(
        &mut self,
        script: Option<&serde_json::Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(project) = self.session.read(cx).current_project(cx) {
            self.edit_project_script(project, script, window, cx);
        }
    }

    fn edit_project_script(
        &mut self,
        project: String,
        script: Option<&serde_json::Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.show_thread_dialog(window, cx, |session, window, cx| {
            ScriptEditor::new(session, project, script, window, cx)
        });
        cx.subscribe_in(
            &editor,
            window,
            |this, editor, event: &DeleteScript, window, cx| {
                let (editor, project, id) =
                    (editor.clone(), event.project.clone(), event.id.clone());
                let dialog = crate::dialog::Confirm {
                    title: tr!("Delete action \"{}\"?", _ = event.name).into(),
                    description: Some(t("This action cannot be undone.").into()),
                    action: Some(crate::dialog::Action {
                        label: t("Delete action"),
                        destructive: true,
                        small: false,
                    }),
                    ..Default::default()
                };
                let on_confirm: Box<ConfirmAction> = Box::new(move |this, _, cx| {
                    editor.update(cx, |_, cx| cx.emit(crate::dialog::Dismissed));
                    this.session
                        .update(cx, |session, cx| session.delete_script(&project, &id, cx));
                });
                this.ask(PendingConfirmArgs { dialog, on_confirm }, window, cx);
            },
        )
        .detach();
    }

    fn exit_threads(
        &mut self,
        event: &RequestThreadExit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (exit, threads) = (event.exit, event.threads.clone());
        let setting = match exit {
            ThreadExit::Unpin => "confirmThreadUnpin",
            ThreadExit::Archive => "confirmThreadArchive",
            ThreadExit::Delete => "confirmThreadDelete",
        };
        let side_chat = event.threads.first().is_some_and(|id| {
            let threads = &self.session.read(cx).shell.threads;
            threads
                .get(id)
                .is_some_and(t3_client::t3_protocol::shell::ThreadShell::is_side_chat)
        });
        let run = move |this: &mut Self, cx: &mut Context<Self>| {
            this.session.update(cx, |session, cx| {
                for thread in threads.clone() {
                    match exit {
                        ThreadExit::Unpin => session.unpin(thread, cx),
                        ThreadExit::Archive => session.archive(thread, cx),
                        ThreadExit::Delete if side_chat => session.delete_side_chat(thread, cx),
                        ThreadExit::Delete => session.delete(thread, cx),
                    }
                }
            });
        };
        let asks = crate::settings::store::client_value(setting, cx)
            .as_bool()
            .unwrap_or(matches!(exit, ThreadExit::Delete));
        if !asks {
            run(self, cx);
            return;
        }
        let shell = &self.session.read(cx).shell;
        let name = event.group.clone().or_else(|| {
            let thread = shell.threads.get(event.threads.first()?)?;
            Some(thread.title.clone())
        });
        let name = name.unwrap_or_else(|| "this thread".to_owned());
        let (title, description) = match (exit, &event.group) {
            (ThreadExit::Unpin, Some(_)) => (
                tr!("Unpin group \"{name}\"?", name),
                Some(t(
                    "This will move the group's threads out of your pinned section.",
                )),
            ),
            (ThreadExit::Unpin, None) => (
                tr!("Unpin thread \"{title}\"?", title = name),
                Some(t("This will move the thread out of your pinned section.")),
            ),
            (ThreadExit::Archive, _) => (tr!("Archive thread \"{title}\"?", title = name), None),
            (ThreadExit::Delete, _) if side_chat => (
                tr!("Delete side chat \"{title}\"?", title = name),
                Some(t("This permanently clears its conversation history.")),
            ),
            (ThreadExit::Delete, _) => (
                tr!("Delete thread \"{title}\"?", title = name),
                Some(t(
                    "This permanently clears conversation history for this thread.",
                )),
            ),
        };
        if self.palette.is_some() {
            self.close_palette(false, window, cx);
        }
        self.ask(
            PendingConfirmArgs {
                dialog: crate::dialog::Confirm {
                    title: title.into(),
                    description: description.map(Into::into),
                    ..Default::default()
                },
                on_confirm: Box::new(move |this, _, cx| run(this, cx)),
            },
            window,
            cx,
        );
    }

    pub fn close_custom_snooze(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._custom_snooze_events = None;
        if self.custom_snooze.take().is_some()
            && let Some(handle) = self.custom_snooze_return.take()
        {
            window.focus(&handle, cx);
        }
        cx.notify();
    }

    /// Opens settings on `path` (or moves the open modal there).
    pub fn open_settings(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        use crate::settings::{Page, SettingsEvent, SettingsView};
        if self.session.read(cx).machines.is_empty() {
            return;
        }
        let dialog = match path {
            crate::palette::USE_IN_ANOTHER_APP => Some("mcp-in-another-app"),
            crate::composer::model_picker::ADD_PROVIDER => Some("add-provider"),
            _ => None,
        };
        let page = path.split('?').next().and_then(Page::from_path);
        let page = page.unwrap_or(Page::General);
        let arrive = move |settings: &mut SettingsView, cx: &mut Context<SettingsView>| {
            settings.navigate(page, cx);
            if let Some(dialog) = dialog {
                crate::settings::pages::wizard::open(settings, dialog, cx);
            }
        };
        if let Some(settings) = self.settings.clone() {
            settings.update(cx, arrive);
            return;
        }
        if self.palette.is_some() {
            self.close_palette(false, window, cx);
        }
        self.settings_return = window.focused(cx);
        let settings = cx.new(|cx| SettingsView::new(self.session.clone(), page, window, cx));
        if dialog.is_some() {
            settings.update(cx, arrive);
        }
        // `ComposerAddProviderDialog`: the dialog opens over the chat.
        if path == crate::composer::model_picker::ADD_PROVIDER {
            settings.update(cx, |settings, _| settings.alone = true);
        }
        self._settings_events = Some(cx.subscribe_in(
            &settings,
            window,
            |this, _, event: &SettingsEvent, window, cx| match event {
                SettingsEvent::Close => this.close_settings(window, cx),
                SettingsEvent::EditTheme(session) => {
                    this.open_theme_editor(session.clone(), window, cx);
                }
                SettingsEvent::AddTheme => this.open_theme_add(window, cx),
                SettingsEvent::SignIn { machine, server } => {
                    let settings = this.settings.as_ref().map(Entity::downgrade);
                    this.show_thread_dialog(window, cx, |session, window, cx| {
                        let asked = (*machine, server.clone());
                        crate::mcp_sign_in::SignInDialog::of_gateway(
                            session,
                            asked,
                            move |cx| {
                                let settings =
                                    settings.as_ref().and_then(gpui_kit::WeakEntity::upgrade);
                                if let Some(settings) = settings {
                                    settings.update(cx, crate::settings::pages::tools::check);
                                }
                            },
                            window,
                            cx,
                        )
                    });
                }
                SettingsEvent::EditScript { project, script } => {
                    this.edit_project_script(project.clone(), script.as_ref(), window, cx);
                }
                SettingsEvent::PickIconFile {
                    server,
                    cwd,
                    project,
                } => {
                    if this.palette.is_none() {
                        this.toggle_palette(window, cx);
                    }
                    if let Some(palette) = this.palette.clone() {
                        let elsewhere = this.session.read(cx).primary().key == *server;
                        let target = (*server, cwd.clone(), project.clone());
                        palette.update(cx, |palette, cx| {
                            palette.open_icon_files(target, elsewhere, window, cx);
                        });
                    }
                }
                SettingsEvent::OpenWelcome => {
                    this.close_settings(window, cx);
                    this.welcome.update(cx, crate::welcome::WelcomeView::open);
                    this.welcome_open = true;
                    cx.notify();
                }
                SettingsEvent::ImportProjects(server) => {
                    let server = *server;
                    this.close_settings(window, cx);
                    this.welcome
                        .update(cx, |welcome, cx| welcome.import_projects(server, cx));
                    this.welcome_open = true;
                    cx.notify();
                }
                SettingsEvent::Confirm {
                    title,
                    description,
                    answer,
                    action,
                } => {
                    let action = action.clone();
                    this.ask(
                        PendingConfirmArgs {
                            dialog: crate::dialog::Confirm {
                                title: title.clone(),
                                description: Some(description.clone()),
                                action: *answer,
                                ..Default::default()
                            },
                            on_confirm: Box::new(move |this, _, cx| {
                                if let Some(settings) = this.settings.clone() {
                                    settings.update(cx, |settings, cx| {
                                        settings.run_confirmed(action.clone(), cx);
                                    });
                                }
                            }),
                        },
                        window,
                        cx,
                    );
                }
            },
        ));
        self.settings = Some(settings);
        cx.notify();
    }

    /// The Usage modal; Escape, the close button or the backdrop close it.
    pub fn open_usage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.usage.is_some() || self.session.read(cx).machines.is_empty() {
            return;
        }
        if self.settings.is_some() {
            self.close_settings(window, cx);
        }
        let return_focus = window.focused(cx);
        let usage = cx.new(|cx| crate::usage::UsageView::new(self.session.clone(), window, cx));
        self._usage_events = Some(cx.subscribe_in(
            &usage,
            window,
            move |this, _, event: &crate::usage::UsageEvent, window, cx| match event {
                crate::usage::UsageEvent::Close => {
                    this.usage = None;
                    this._usage_events = None;
                    if let Some(handle) = return_focus.clone() {
                        window.focus(&handle, cx);
                    }
                    cx.notify();
                }
            },
        ));
        self.usage = Some(usage);
        cx.notify();
    }

    pub fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._settings_events = None;
        if let Some(settings) = self.settings.take() {
            settings.update(cx, crate::settings::SettingsView::leave);
            self.settings_leaving = Some(settings.clone());
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(crate::settings::MOTION)
                    .await;
                this.update(cx, |this, cx| {
                    if this.settings_leaving.as_ref() == Some(&settings) {
                        this.settings_leaving = None;
                        cx.notify();
                    }
                })
            })
            .detach();
        }
        match self.settings_return.take() {
            Some(handle) => window.focus(&handle, cx),
            None => self
                .composer
                .update(cx, |composer, cx| composer.focus(window, cx)),
        }
        cx.notify();
    }

    fn record_interaction(&mut self, cx: &mut Context<Self>) {
        self.activity
            .update(cx, crate::activity::Activity::record_interaction);
    }

    /// `commandPalette.toggle`.
    pub fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(palette) = self.palette.clone() {
            // From a file search the shortcut goes to the commands.
            if !palette.update(cx, |palette, cx| palette.leave_finder(window, cx)) {
                self.close_palette(false, window, cx);
            }
            return;
        }
        if self.session.read(cx).machines.is_empty() {
            return;
        }
        self.palette_return = window.focused(cx);
        // `closeOpenPopups`: a press outside everything, which closes what is open under it.
        window.defer(cx, |window, cx| {
            let position = gpui_kit::point(px(-1.), px(-1.));
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseDown(gpui_kit::MouseDownEvent {
                    button: gpui_kit::MouseButton::Left,
                    position,
                    modifiers: gpui_kit::Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseUp(gpui_kit::MouseUpEvent {
                    button: gpui_kit::MouseButton::Left,
                    position,
                    modifiers: gpui_kit::Modifiers::default(),
                    click_count: 1,
                }),
                cx,
            );
        });
        let copy = self.right_panel.read(cx).copy_target(cx);
        let palette = {
            let links = self.composer.read(cx).prompt_links(cx);
            cx.new(|cx| Palette::new(self.session.clone(), copy, links, window, cx))
        };
        self._palette_events = Some(cx.subscribe_in(
            &palette,
            window,
            |this, _, event: &PaletteEvent, window, cx| match event {
                PaletteEvent::Close { focus_composer } => {
                    this.close_palette(*focus_composer, window, cx);
                }
                PaletteEvent::FindInThread(at) => {
                    this.close_palette(false, window, cx);
                    this.thread_view_entity
                        .update(cx, |view, cx| view.find_at(at, window, cx));
                }
                PaletteEvent::OpenSettings(path) => {
                    this.close_palette(false, window, cx);
                    this.open_settings(path, window, cx);
                }
                PaletteEvent::OpenPanel(surface) => {
                    this.close_palette(false, window, cx);
                    this.right_panel
                        .update(cx, |panel, cx| panel.open(surface.clone(), cx));
                }
                PaletteEvent::OpenFile { path, line } => {
                    this.close_palette(false, window, cx);
                    this.right_panel.update(cx, |panel, cx| {
                        panel.open_file(path, true, cx);
                        panel.files.update(cx, |files, cx| {
                            files.reveal_line(path.clone(), *line, cx);
                        });
                    });
                }
                PaletteEvent::ToggleThemeEditor => {
                    this.close_palette(false, window, cx);
                    this.toggle_theme_editor(window, cx);
                }
                PaletteEvent::PickIcon(path) => {
                    this.close_palette(false, window, cx);
                    this.set_project_icon(path, cx);
                }
                PaletteEvent::BrowseIcon => {
                    let picked = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                        files: true,
                        directories: false,
                        multiple: false,
                        prompt: Some(t("Choose project icon").into()),
                    });
                    cx.spawn_in(window, async move |this, cx| {
                        let Ok(Ok(Some(paths))) = picked.await else {
                            return;
                        };
                        let Some(path) = paths.first().map(|path| path.display().to_string())
                        else {
                            return;
                        };
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.close_palette(false, window, cx);
                            this.set_project_icon(&path, cx);
                        });
                    })
                    .detach();
                }
                PaletteEvent::BrowseFolder => {
                    let picked = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                        files: false,
                        directories: true,
                        multiple: false,
                        prompt: None,
                    });
                    let palette = this.palette.clone();
                    cx.spawn_in(window, async move |this, cx| {
                        let Ok(Ok(Some(paths))) = picked.await else {
                            return;
                        };
                        let _ = this.update(cx, |this, cx| {
                            let asked = this.palette.clone().filter(|_| this.palette == palette);
                            if let (Some(palette), Some(path)) = (asked, paths.first()) {
                                let path = path.display().to_string();
                                palette.update(cx, |palette, cx| palette.picked_folder(&path, cx));
                            }
                        });
                    })
                    .detach();
                }
                PaletteEvent::LinkPullRequest(thread) => {
                    this.link_pull_request(thread.clone(), window, cx);
                }
            },
        ));
        self.palette = Some(palette);
        cx.notify();
    }

    fn set_project_icon(&self, path: &str, cx: &mut Context<Self>) {
        if let Some(settings) = &self.settings {
            settings.update(cx, |settings, cx| settings.set_project_file(path, cx));
        }
    }

    /// `filePicker.toggle` and `projectSearch.toggle`.
    fn toggle_finder(&mut self, contents: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.is_none() {
            self.toggle_palette(window, cx);
        }
        if let Some(palette) = self.palette.clone() {
            palette.update(cx, |palette, cx| {
                palette.toggle_finder(contents, window, cx);
            });
        }
    }

    pub fn close_palette(
        &mut self,
        focus_composer: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._palette_events = None;
        if let Some(palette) = self.palette.take() {
            palette.update(cx, Palette::leave);
            self.palette_leaving = Some(palette.clone());
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(crate::palette::MOTION).await;
                this.update(cx, |this, cx| {
                    if this.palette_leaving.as_ref() == Some(&palette) {
                        this.palette_leaving = None;
                        cx.notify();
                    }
                })
            })
            .detach();
        }
        match self.palette_return.take() {
            Some(handle) if !focus_composer => window.focus(&handle, cx),
            _ => self
                .composer
                .update(cx, |composer, cx| composer.focus(window, cx)),
        }
        cx.notify();
    }

    /// `chat.newLocal`: a new thread in the current project.
    /// `SidebarRail`: a 16px strip centred on the sidebar's edge. Dragging it resizes the
    /// sidebar between 13rem and what leaves the main column 40rem, dragging it far enough in
    /// collapses the sidebar, and a double click restores 16rem.
    fn sidebar_rail(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let line = theme.sidebar_border;
        let width = f32::from(crate::theme::sidebar_width(window));
        div()
            .id("sidebar-rail")
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(width - 9.))
            .w(dp(16.))
            .cursor_col_resize()
            .group("sidebar-rail")
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(dp(8.))
                    .w(dp(2.))
                    .when(self.sidebar_drag.is_some(), |this| this.bg(line))
                    .group_hover("sidebar-rail", move |style| style.bg(line)),
            )
            .when(self.sidebar_drag.is_none(), |rail| {
                rail.tip(t("Drag to resize sidebar"))
            })
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, event: &gpui_kit::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if event.click_count >= 2 {
                        this.reset_sidebar_width(cx);
                        return;
                    }
                    let width = f32::from(crate::theme::sidebar_width(window));
                    this.sidebar_drag = Some(SidebarDrag {
                        start_x: f32::from(event.position.x),
                        start_width: width,
                        width,
                        collapse: false,
                        moved: false,
                    });
                    cx.notify();
                }),
            )
    }

    /// Follows the pointer anywhere in the window while the rail is held.
    fn sidebar_drag_listener(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        gpui_kit::canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let moved = entity.clone();
                window.on_mouse_event(
                    move |event: &gpui_kit::MouseMoveEvent, phase, window, cx| {
                        if phase == gpui_kit::DispatchPhase::Bubble {
                            moved.update(cx, |this, cx| {
                                // A press and release within one frame ends before this listens.
                                if event.pressed_button.is_some() {
                                    this.drag_sidebar(f32::from(event.position.x), window, cx);
                                } else {
                                    this.finish_sidebar_drag(cx);
                                }
                            });
                        }
                    },
                );
                let released = entity.clone();
                window.on_mouse_event(move |_: &gpui_kit::MouseUpEvent, phase, _, cx| {
                    if phase == gpui_kit::DispatchPhase::Bubble {
                        released.update(cx, Self::finish_sidebar_drag);
                    }
                });
            },
        )
        .absolute()
        .size_0()
    }

    fn drag_sidebar(&mut self, x: f32, window: &Window, cx: &mut Context<Self>) {
        let Some(drag) = self.sidebar_drag.as_mut() else {
            return;
        };
        let min = crate::theme::sidebar_min_width();
        let raw = drag.start_width + (x - drag.start_x);
        drag.moved |= (x - drag.start_x).abs() > 2.;
        drag.collapse = raw < min * (1. - SIDEBAR_COLLAPSE_DRAG_RATIO);
        let next = raw.clamp(min, crate::theme::sidebar_max_width(window));
        // `shouldAcceptWidth`: it grows only while the main column keeps 40rem.
        let viewport = f32::from(window.viewport_size().width);
        if next <= drag.width || viewport - next >= 640. {
            drag.width = next;
        }
        crate::theme::set_sidebar_preferred_width(drag.width);
        cx.notify();
    }

    fn finish_sidebar_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.sidebar_drag.take() else {
            return;
        };
        // `commitSidebarWidth`: the width is stored even when the drag collapses the sidebar.
        crate::theme::set_sidebar_preferred_width(drag.width);
        if drag.moved || (drag.width - drag.start_width).abs() >= 0.5 {
            crate::settings::store::set_client(
                vec![(
                    "threadSidebarWidth".into(),
                    serde_json::Value::from(drag.width),
                )],
                cx,
            );
        }
        if drag.moved && drag.collapse {
            self.set_sidebar_open(false, cx);
        }
        cx.notify();
    }

    fn set_sidebar_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.sidebar_open = open;
        crate::settings::store::set_client(vec![(SIDEBAR_OPEN_KEY.into(), open.into())], cx);
        cx.notify();
    }

    fn open_sidebar_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sheet = SidebarSheet {
            focus: cx.focus_handle(),
            restore: window.focused(cx),
        };
        self.sidebar_sheet = Some(sheet);
        // `Sheet` focuses its first tab stop, the sidebar toggle.
        let toggle = self.sidebar_entity.read(cx).toggle_focus.clone();
        window.focus(&toggle, cx);
        self.sidebar_entity.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    fn close_sidebar_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sheet) = self.sidebar_sheet.take() else {
            return;
        };
        if sheet.focus.contains_focused(window, cx)
            && let Some(handle) = sheet.restore
        {
            window.focus(&handle, cx);
        }
        cx.notify();
    }

    /// The mobile `Sheet`: `bg-background/60` over the page (no backdrop blur in GPUI) and the
    /// sidebar from the left edge, `border-e`; a press outside or Escape closes it.
    fn sidebar_sheet_layer(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let focus = self
            .sidebar_sheet
            .as_ref()
            .map(|sheet| sheet.focus.clone())
            .unwrap_or_else(|| cx.focus_handle());
        div()
            .id("sidebar-sheet")
            .absolute()
            .inset_0()
            .track_focus(&focus)
            .on_key_down(
                cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_sidebar_sheet(window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .child(
                div()
                    .id("sidebar-sheet-backdrop")
                    .absolute()
                    .inset_0()
                    .bg(theme.background.opacity(0.6))
                    .on_mouse_down(
                        gpui_kit::MouseButton::Left,
                        cx.listener(|this, _, window, cx| this.close_sidebar_sheet(window, cx)),
                    ),
            )
            .child(
                div()
                    .id("sidebar-sheet-popup")
                    .absolute()
                    .top_0()
                    .left_0()
                    .bottom_0()
                    .occlude()
                    .child(
                        self.sidebar.clone().cached(
                            StyleRefinement::default()
                                .w(crate::theme::sidebar_width(window))
                                .h_full(),
                        ),
                    ),
            )
    }

    /// `resetSidebarWidth`: forgets the stored width.
    fn reset_sidebar_width(&mut self, cx: &mut Context<Self>) {
        crate::theme::set_sidebar_preferred_width(256.);
        crate::settings::store::set_client(
            vec![("threadSidebarWidth".into(), serde_json::Value::Null)],
            cx,
        );
        cx.notify();
    }

    /// `chat.new` and the sidebar's New thread button: with one project group (or none), or
    /// with Shift, a new thread in the current project; otherwise the palette's project picker.
    /// "No project" counts as a group once it exists (`groupScratchProjects`).
    pub fn new_thread(&mut self, shift: bool, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let has_scratch = session
            .shell
            .projects
            .iter()
            .any(|project| session.is_scratch(project));
        let groups = crate::project_groups::groups(session, cx);
        let groups = (groups.iter())
            .filter(|group| !session.is_scratch(group.representative))
            .count()
            + usize::from(has_scratch);
        if shift || groups <= 1 {
            if session.current_project(cx).is_some() {
                self.new_local_thread(window, cx);
                return;
            }
            if groups == 0 {
                return;
            }
        }
        self.open_new_thread_in(window, cx);
    }

    fn open_new_thread_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.is_none() {
            self.toggle_palette(window, cx);
        }
        if let Some(palette) = self.palette.clone() {
            palette.update(cx, |palette, cx| palette.open_new_thread_in(window, cx));
        }
    }

    fn new_local_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let project = self.session.read(cx).current_project(cx);
        if let Some(project) = project {
            self.session
                .update(cx, |session, cx| session.start_draft(project, cx));
            self.composer
                .update(cx, |composer, cx| composer.focus(window, cx));
        }
    }

    /// `chat.newWithoutProject`: a new thread in "No project", while the server offers it.
    fn new_scratch_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.read(cx).scratch_root().is_none() {
            return;
        }
        self.session.update(cx, Session::start_scratch);
        self.composer
            .update(cx, |composer, cx| composer.focus(window, cx));
    }

    pub fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let was_open = self.terminal.read(cx).is_open(cx);
        self.terminal
            .update(cx, |drawer, cx| drawer.toggle(window, cx));
        if was_open {
            self.composer
                .update(cx, |composer, cx| composer.focus(window, cx));
        }
    }

    /// Answers the pending confirmation: Confirm runs its action, Cancel just dismisses.
    fn issues_page(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::issues::IssuesView> {
        let session = &self.session;
        self.issues
            .get_or_insert_with(|| {
                cx.new(|cx| crate::issues::IssuesView::new(session.clone(), window, cx))
            })
            .clone()
    }

    fn pull_requests_page(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::pull_requests::PullRequestsView> {
        let session = &self.session;
        self.pull_requests
            .get_or_insert_with(|| {
                cx.new(|cx| {
                    crate::pull_requests::PullRequestsView::new(session.clone(), window, cx)
                })
            })
            .clone()
    }

    /// A workflow run's issue or pull request on its own page, open in the panel.
    fn open_linked_page(
        &mut self,
        subject: &crate::workflows::Subject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = if let Some(reference) = subject.pull_request() {
            self.pull_requests_page(window, cx)
                .update(cx, |view, cx| view.show(reference, None, window, cx));
            crate::session::Page::PullRequests
        } else {
            self.issues_page(window, cx)
                .update(cx, |view, cx| view.select(subject.issue_entry(), cx));
            crate::session::Page::Issues
        };
        self.session
            .update(cx, |session, cx| session.open_page(page, cx));
    }

    fn make_workflows(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::workflows::WorkflowsView> {
        use crate::workflows::WorkflowsEvent;
        let session = self.session.clone();
        let view = cx.new(|cx| crate::workflows::WorkflowsView::new(session, cx));
        cx.subscribe_in(
            &view,
            window,
            |this, _, event: &WorkflowsEvent, window, cx| match event {
                WorkflowsEvent::OpenSettings(path) => this.open_settings(path, window, cx),
                WorkflowsEvent::OpenPage(subject) => this.open_linked_page(subject, window, cx),
                WorkflowsEvent::Confirm {
                    title,
                    description,
                    action,
                } => {
                    let action = action.clone();
                    this.ask(
                        PendingConfirmArgs {
                            dialog: crate::dialog::Confirm {
                                title: title.clone(),
                                description: Some(description.clone()),
                                ..Default::default()
                            },
                            on_confirm: Box::new(move |this, window, cx| {
                                if let Some(view) = this.workflows.clone() {
                                    view.update(cx, |view, cx| {
                                        view.confirmed(action.clone(), window, cx);
                                    });
                                }
                            }),
                        },
                        window,
                        cx,
                    );
                }
            },
        )
        .detach();
        view
    }

    /// Opens a confirmation. Like `AlertDialog` with no `dialog-action` button, Cancel takes
    /// focus, so Enter cancels; Tab reaches Confirm.
    fn ask(&mut self, args: PendingConfirmArgs, window: &mut Window, cx: &mut Context<Self>) {
        let restore = window.focused(cx);
        let focus = crate::dialog::ConfirmFocus::new(cx);
        window.focus(&focus.cancel, cx);
        self.confirm = Some(PendingConfirm {
            dialog: args.dialog,
            on_confirm: args.on_confirm,
            focus,
            restore,
        });
        cx.notify();
    }

    pub fn answer_confirm(&mut self, accept: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pending) = self.confirm.take() {
            if let Some(handle) = pending.restore {
                window.focus(&handle, cx);
            } else {
                window.focus(&self.focus, cx);
            }
            if accept {
                (pending.on_confirm)(self, window, cx);
            }
        }
        cx.notify();
    }

    fn confirm_dialog(&self, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        let pending = self.confirm.as_ref()?;
        let theme = theme(cx).clone();
        let cancel = cx.entity().downgrade();
        let accept = cx.entity().downgrade();
        Some(crate::dialog::render(
            &pending.dialog,
            &pending.focus,
            &theme,
            move |window, cx| {
                let _ = cancel.update(cx, |this, cx| this.answer_confirm(false, window, cx));
            },
            move |window, cx| {
                let _ = accept.update(cx, |this, cx| this.answer_confirm(true, window, cx));
            },
        ))
    }

    /// The header's right-panel toggle.
    /// `editor.openFavorite`: what the Files header's open button opens, else the thread's folder.
    fn open_favorite_editor(&mut self, cx: &mut Context<Self>) {
        let files = self.right_panel.read(cx).files.clone();
        if self.right_panel.read(cx).shows_files(cx)
            && files.update(cx, super::files::FilesPanel::open_favorite)
        {
            return;
        }
        if let Some((cwd, _)) = files.read(cx).workspace(cx) {
            self.session
                .update(cx, |session, cx| session.open_in_preferred(cwd, false, cx));
        }
    }

    /// `FirstRunGate`: once the shell and the providers are in, a computer that has never
    /// finished onboarding gets the Welcome page if it is fresh (no projects, at most one
    /// thread); otherwise onboarding is recorded as done, like `persistCompletion`.
    /// The system's title for the window: the open thread, or the app.
    fn name_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let for_reader = crate::settings::store::client_value("screenReaderWindowTitle", cx)
            == serde_json::Value::Bool(true);
        let title = crate::announce::window_title(self.session.read(cx), for_reader);
        if self.window_title != title {
            window.set_window_title(&title);
            self.window_title = title;
        }
    }

    fn check_first_run(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        if session.needs_pairing() {
            self.first_run_decided = false;
            self.welcome_open = false;
            return;
        }
        if self.first_run_decided || session.is_loading() || session.primary().providers.is_empty()
        {
            return;
        }
        self.first_run_decided = true;
        let fresh = crate::welcome::is_fresh_workspace(session);
        if crate::welcome::onboarding_completed(cx) {
            return;
        }
        if fresh {
            self.welcome.update(cx, crate::welcome::WelcomeView::open);
            self.welcome_open = true;
        } else {
            crate::welcome::complete_onboarding(cx);
        }
    }

    pub fn toggle_right_panel(&mut self, cx: &mut Context<Self>) {
        self.right_panel.update(cx, RightPanel::toggle);
    }

    pub fn pair(&mut self, cx: &mut Context<Self>) {
        let url = self.server_input.read(cx).value().to_string();
        let pairing = self.pairing_input.read(cx).value().to_string();
        self.session
            .update(cx, |session, cx| session.pair(url, pairing, cx));
    }

    /// The web's pairing page (`PairingRouteSurface` in a `StandalonePage`), plus the server URL
    /// a native client needs (a pairing link fills it in).
    fn pairing_screen(
        &self,
        error: Option<SharedString>,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        use crate::standalone;
        let theme = theme(cx).clone();
        let input = |state: &Entity<InputState>| {
            standalone::field(
                Input::new(state).appearance(false).px_0().h(dp(30.)),
                &theme,
            )
        };
        standalone::page(
            &theme,
            vec![
                standalone::header(
                    "Pair with this environment",
                    t("Enter a pairing token to start a session with this environment."),
                    &theme,
                )
                .into_any_element(),
                div()
                    .mt_6()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(standalone::labelled(
                        t("Server URL"),
                        input(&self.server_input),
                        &theme,
                    ))
                    .child(standalone::labelled(
                        t("Pairing token"),
                        input(&self.pairing_input),
                        &theme,
                    ))
                    .children(error.map(|error| standalone::error_alert(error, &theme)))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                button(
                                    "pair",
                                    if busy { t("Pairing...") } else { t("Continue") },
                                    ButtonKind::Primary,
                                    &theme,
                                )
                                .when(busy, |button| button.opacity(0.64))
                                .on_click(cx.listener(|this, _, _, cx| this.pair(cx))),
                            )
                            .child(
                                crate::settings::widgets::outline_button(
                                    "reload",
                                    None,
                                    t("Reload app"),
                                    false,
                                    &theme,
                                )
                                .when(busy, |button| button.opacity(0.64))
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.session.update(cx, Session::reload_pairing);
                                    },
                                )),
                            ),
                    )
                    .into_any_element(),
                standalone::note(&theme)
                    .mt_6()
                    .child(
                        t("This environment accepts one-time pairing tokens. Pairing links can open this page directly, or you can paste the token here."),
                    )
                    .into_any_element(),
            ],
        )
    }

    fn failed_screen(
        &self,
        message: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = theme(cx).clone();
        div()
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(icon("unplug", dp(20.), theme.muted_foreground))
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(t("Could not reach the server")),
            )
            .child(
                div()
                    .max_w(dp(420.))
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(message),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .children((!self.session.read(cx).saved.own).then(|| {
                        button("forget", "Pair again", ButtonKind::Outline, &theme).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.session.update(cx, |session, cx| {
                                    session.remove_machine(session.current, cx);
                                });
                            }),
                        )
                    }))
                    .child(
                        button("retry", t("Retry"), ButtonKind::Primary, &theme).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.session.update(cx, |session, cx| {
                                    session.retry(session.current, cx);
                                });
                            }),
                        ),
                    ),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let modal = self.confirm.is_some();
        if self.right_panel.read(cx).modal_open != modal {
            self.right_panel.update(cx, |panel, cx| {
                panel.modal_open = modal;
                cx.notify();
            });
        }
        crate::frames::frame_started();
        let panel_share = self
            .right_panel
            .update(cx, |panel, cx| panel.share(window, cx));
        let panel_maximized = self.right_panel.read(cx).is_maximized(cx);
        let panel_width = self
            .right_panel
            .update(cx, |panel, cx| panel.width(window, cx));
        self.note_place(cx);
        let page = self.session.read(cx).page;
        match page {
            crate::session::Page::Issues => {
                self.issues_page(window, cx);
            }
            crate::session::Page::PullRequests => {
                self.pull_requests_page(window, cx);
            }
            _ => {}
        }
        if page == crate::session::Page::Workflows && self.workflows.is_none() {
            self.workflows = Some(self.make_workflows(window, cx));
        }
        if page != self.last_page {
            // Workflows takes the threads sidebar's width while it is open.
            if page == crate::session::Page::Workflows {
                self.sidebar_before_workflows = std::mem::take(&mut self.sidebar_open);
                if let Some(view) = &self.workflows {
                    view.update(cx, |view, _| view.opened());
                }
            } else if self.last_page == crate::session::Page::Workflows
                && std::mem::take(&mut self.sidebar_before_workflows)
            {
                self.sidebar_open = true;
            }
            self.last_page = page;
            self.close_sidebar_sheet(window, cx);
            if let (crate::session::Page::PullRequests, Some(view)) =
                (page, self.pull_requests.clone())
            {
                window.defer(cx, move |window, cx| {
                    view.update(cx, |view, cx| view.focus_search(window, cx));
                });
            }
        }
        let mobile = crate::theme::is_mobile(window);
        let inline_sidebar = self.sidebar_open && !mobile;
        // A drag past the collapse point shows it collapsed until the pointer lets go.
        let shows_sidebar =
            inline_sidebar && !self.sidebar_drag.as_ref().is_some_and(|drag| drag.collapse);
        let sidebar_share = self
            .sidebar_slide
            .at(shows_sidebar, (page, mobile), window, cx);
        crate::theme::set_sidebar_share(sidebar_share);
        let issues: Option<AnyView> = match page {
            crate::session::Page::Issues => self.issues.clone().map(Into::into),
            crate::session::Page::PullRequests => self.pull_requests.clone().map(Into::into),
            crate::session::Page::Workflows => self.workflows.clone().map(Into::into),
            crate::session::Page::Chat => None,
        };
        if window.focused(cx).is_none() {
            let focus = self.focus.clone();
            window.defer(cx, move |window, cx| {
                if window.focused(cx).is_none() {
                    window.focus(&focus, cx);
                }
            });
        }
        let theme = theme(cx).clone();
        crate::prefs::set_display_scale(window.scale_factor());
        let root = crate::assets::base_text(div())
            .id("workspace")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .bg(theme.background)
            .font_family(ui_font())
            // `pointermove`, `keydown`, `wheel`: the activity report's recent-interaction signal.
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| this.record_interaction(cx)))
            .on_mouse_move(cx.listener(|this, _, _, cx| this.record_interaction(cx)))
            .on_scroll(cx.listener(|this, _, _, cx| this.record_interaction(cx)))
            .capture_key_up(cx.listener(|this, event: &gpui_kit::KeyUpEvent, _, cx| {
                this.quit_key_up(event, cx);
                let keys = &event.keystroke;
                this.dictation_released(Some(&keys.key), keys.modifiers, cx);
            }))
            .capture_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _, cx| {
                this.record_interaction(cx);
                if this.quit_key_down(event, cx) {
                    cx.stop_propagation();
                    return;
                }
                // A fresh undo notice owns mod+z even in a text field, until another key
                // (`threadUndoClaimsShortcut`).
                let keys = &event.keystroke;
                let is_undo = keys.key == "z"
                    && keys.modifiers.secondary(cx)
                    && !keys.modifiers.shift
                    && !keys.modifiers.alt;
                let undone = this.session.update(cx, |session, cx| {
                    if is_undo && session.undo_claims_shortcut {
                        session.undo_thread_action(cx)
                    } else {
                        session.undo_claims_shortcut = false;
                        false
                    }
                });
                if undone {
                    cx.stop_propagation();
                }
            }))
            .on_key_down(
                cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    this.unclaimed_key(event, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, run: &crate::composer::keys::Run, window, cx| {
                    this.run_composer_command(&run.0, window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &crate::voice::Dictate, window, cx| {
                let away =
                    this.is_covered() || this.session.read(cx).page != crate::session::Page::Chat;
                if this.voice.read(cx).is_busy() {
                    this.voice.update(cx, |voice, cx| voice.chord(None, cx));
                } else if !away {
                    Composer::dictate(&this.composer, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, window, cx| {
                if crate::theme::is_mobile(window) {
                    if this.sidebar_sheet.is_some() {
                        this.close_sidebar_sheet(window, cx);
                    } else {
                        this.open_sidebar_sheet(window, cx);
                    }
                } else {
                    this.set_sidebar_open(!this.sidebar_open, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleRightPanel, window, cx| {
                this.toggle_right_panel(cx);
                if window.focused(cx).is_none() {
                    window.focus(
                        &gpui_kit::Focusable::focus_handle(this.right_panel.read(cx), cx),
                        cx,
                    );
                }
            }))
            .on_action(cx.listener(|this, _: &OpenFavoriteEditor, _, cx| {
                this.open_favorite_editor(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleDiff, _, cx| {
                this.right_panel.update(cx, RightPanel::toggle_diff);
            }))
            .on_action(cx.listener(|this, _: &ToggleRightPanelMaximized, _, cx| {
                this.right_panel.update(cx, RightPanel::toggle_maximized);
            }))
            .on_action(cx.listener(|this, _: &CloseRightPanelSurface, _, cx| {
                this.right_panel.update(cx, RightPanel::close_active);
            }))
            .on_action(cx.listener(|this, _: &NewRightPanelSurface, window, cx| {
                this.right_panel.update(cx, |panel, cx| {
                    if panel.is_open(cx) && !panel.modal_open {
                        panel.open_add_menu(window, cx);
                    }
                });
            }))
            .on_action(cx.listener(|this, _: &ToggleTerminal, window, cx| {
                this.toggle_terminal(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleThreadDetails, window, cx| {
                this.details
                    .update(cx, |details, cx| details.toggle(window, cx));
            }))
            .on_action(cx.listener(|this, script: &crate::RunScript, _, cx| {
                this.details
                    .update(cx, |details, cx| details.run_script_id(&script.0, cx));
            }))
            .on_action(cx.listener(|this, _: &TogglePalette, window, cx| {
                this.toggle_palette(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &crate::ToggleFilePicker, window, cx| {
                    this.toggle_finder(false, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::ToggleProjectSearch, window, cx| {
                    this.toggle_finder(true, window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &crate::CiteSelection, window, cx| {
                let quotes = this.thread_view_entity.read(cx).quotes.clone();
                quotes.update(cx, |quotes, cx| quotes.cite(window, cx));
            }))
            .on_action(cx.listener(|this, _: &crate::FindInThread, window, cx| {
                if this.palette.is_some() {
                    this.close_palette(false, window, cx);
                }
                match (this.session.read(cx).page, this.pull_requests.clone()) {
                    (crate::session::Page::Chat, _) => this
                        .thread_view_entity
                        .update(cx, |view, cx| view.open_find(window, cx)),
                    (crate::session::Page::PullRequests, Some(view)) => {
                        view.update(cx, |view, cx| view.find(window, cx));
                    }
                    _ => {}
                }
            }))
            .on_action(cx.listener(|this, go: &navigation::Go, window, cx| {
                this.go(&go.0, window, cx);
            }))
            .on_mouse_down(
                gpui_kit::MouseButton::Navigate(gpui_kit::NavigationDirection::Back),
                cx.listener(|this, _, window, cx| this.go("navigation.back", window, cx)),
            )
            .on_mouse_down(
                gpui_kit::MouseButton::Navigate(gpui_kit::NavigationDirection::Forward),
                cx.listener(|this, _, window, cx| this.go("navigation.forward", window, cx)),
            )
            .on_modifiers_changed(cx.listener(
                |this, event: &gpui_kit::ModifiersChangedEvent, window, cx| {
                    this.quit_modifiers(event, cx);
                    this.dictation_released(None, event.modifiers, cx);
                    let mut stack = window.context_stack().into_iter();
                    let taken = this.is_covered()
                        || stack.any(|within| {
                            within.contains("Terminal")
                                || within.contains(crate::composer::model_picker::CONTEXT)
                        });
                    this.sidebar_entity.update(cx, |sidebar, cx| {
                        sidebar.modifiers_held(event.modifiers, taken, cx);
                    });
                },
            ))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.open_settings("/settings/general", window, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::NewThread, window, cx| {
                this.new_thread(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewLocalThread, window, cx| {
                this.new_local_thread(window, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::OpenUsage, window, cx| {
                this.open_usage(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewScratchThread, window, cx| {
                this.new_scratch_thread(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SettleThread, _, cx| {
                this.session.update(cx, |session, cx| {
                    if let Selection::Thread(id) = session.selection.clone() {
                        session.settle(id, cx);
                    }
                });
            }))
            .on_action(cx.listener(|this, _: &CopyReference, window, cx| {
                if let Some(target) = this.right_panel.read(cx).copy_target(cx) {
                    if this.palette.is_some() {
                        this.close_palette(false, window, cx);
                    }
                    target.copy(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &PinThread, _, cx| {
                if let Some(palette) = this.palette.clone()
                    && palette.update(cx, Palette::pin_highlighted)
                {
                    return;
                }
                this.session.update(cx, |session, cx| {
                    if let Selection::Thread(id) = session.selection.clone() {
                        let thread = session.shell.threads.get(&id);
                        if thread.is_some_and(crate::thread_list::is_pinned) {
                            cx.emit(RequestThreadExit::one(ThreadExit::Unpin, id));
                        } else {
                            session.pin(id, cx);
                        }
                    }
                });
            }))
            .on_action(cx.listener(|this, _: &UndoThreadAction, _, cx| {
                this.session.update(cx, |session, cx| {
                    session.undo_thread_action(cx);
                });
            }));
        let session = self.session.read(cx);
        // Until the only server has answered there is nothing to show but how that is going.
        // The threads of this computer's own server are known from the last time.
        let known = session.saved.own && !session.shell.projects.is_empty();
        let waiting = !session.has_several_machines() && session.client().is_none() && !known;
        match session.failure() {
            error if session.needs_pairing() => {
                let error = session.pairing.error.clone().or(error);
                let busy = session.pairing.busy;
                root.child(self.pairing_screen(error, busy, cx))
            }
            Some(message) if waiting => root.child(self.failed_screen(message, cx)),
            _ if self.welcome_open && session.client().is_some() => {
                root.child(self.welcome.clone())
            }
            None if waiting && session.saved.own => root.child(
                div()
                    .flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .child(gpui_kit::img("images/app-icon.png").size(dp(64.))),
            ),
            None if waiting => root.child(
                div()
                    .flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(t("Connecting…")),
            ),
            _ => {
                root.child(
                    div()
                        .flex()
                        .size_full()
                        .relative()
                        // Cached: a streamed token repaints the timeline, not the sidebar.
                        .when(sidebar_share > 0., |row| {
                            row.child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .justify_end()
                                    .h_full()
                                    .w(crate::theme::sidebar_room(window))
                                    .overflow_hidden()
                                    .child(
                                        self.sidebar.clone().cached(
                                            StyleRefinement::default()
                                                .w(crate::theme::sidebar_width(window))
                                                .h_full()
                                                .flex_none(),
                                        ),
                                    ),
                            )
                        })
                        .when_some(issues.clone(), |row, issues| {
                            row.child(div().flex_1().min_w_0().h_full().child(issues))
                        })
                        // The chat column: thread, then the terminal drawer across its width. A
                        // maximized panel covers it.
                        .when(issues.is_none(), |row| {
                            row.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .h_full()
                                    .min_w_0()
                                    .when(panel_maximized, Styled::hidden)
                                    .child(
                                        div()
                                            .relative()
                                            .flex()
                                            .flex_col()
                                            .flex_1()
                                            .min_h_0()
                                            .w_full()
                                            .child(
                                                self.thread_view.clone().cached(
                                                    StyleRefinement::default()
                                                        .flex_1()
                                                        .min_h_0()
                                                        .w_full(),
                                                ),
                                            )
                                            .child(
                                                div()
                                                    .absolute()
                                                    .top(crate::theme::TOPBAR_HEIGHT)
                                                    .bottom_0()
                                                    .left_0()
                                                    .right_0()
                                                    .child(self.details.clone())
                                                    .child(self.device_float.clone()),
                                            ),
                                    )
                                    .child(self.terminal.clone()),
                            )
                        })
                        // Its content stays at the window's edge, so closing uncovers the chat.
                        .when(panel_share > 0. && issues.is_none(), |row| {
                            let controls =
                                self.right_panel.update(cx, |panel, cx| panel.controls(cx));
                            row.child(
                                div()
                                    .flex()
                                    .justify_end()
                                    .h_full()
                                    .min_w_0()
                                    // Whole, it lets the resize strip reach over its border.
                                    .when(panel_share < 1., Styled::overflow_hidden)
                                    .border_l_1()
                                    .border_color(theme.border)
                                    .map(|panel| {
                                        if panel_maximized {
                                            panel.flex_1()
                                        } else {
                                            panel.flex_none().w(panel_width * panel_share)
                                        }
                                    })
                                    .child(
                                        div()
                                            .h_full()
                                            .min_w_0()
                                            .map(|content| {
                                                if panel_maximized {
                                                    content.flex_1()
                                                } else {
                                                    content.flex_none().w(panel_width - px(1.))
                                                }
                                            })
                                            .child(self.right_panel.clone()),
                                    ),
                            )
                            .child(controls)
                        })
                        .when(inline_sidebar, |row| {
                            row.child(self.sidebar_rail(window, cx))
                        })
                        .when(self.sidebar_sheet.is_none(), |row| {
                            let sidebar = self.sidebar_entity.clone();
                            row.child(sidebar.update(cx, |sidebar, cx| {
                                sidebar.control(inline_sidebar, cx).into_any_element()
                            }))
                        })
                        .when(mobile && self.sidebar_sheet.is_some(), |row| {
                            row.child(self.sidebar_sheet_layer(window, cx))
                        })
                        .when(self.sidebar_drag.is_some(), |row| {
                            row.child(self.sidebar_drag_listener(cx))
                        }),
                )
            }
        }
        .children(self.settings_leaving.clone())
        .children(self.settings.clone())
        .children(self.theme_editor.clone())
        .children(self.usage.clone())
        .children(
            // Over the menus still open under it.
            (self
                .palette_leaving
                .clone()
                .into_iter()
                .chain(self.palette.clone()))
            .map(|palette| gpui_kit::deferred(palette).with_priority(5)),
        )
        .children(self.custom_snooze.clone())
        .children(self.guest_share.clone())
        .children(self.thread_dialog.clone())
        .children(self.lightbox.clone())
        .children(
            self.attachment_preview
                .as_ref()
                .map(|preview| attachment_view::dialog(preview, window, &theme)),
        )
        .children(self.theme_add.clone())
        .children(self.device_setup.clone())
        .child(self.link_menu.clone())
        .child(self.voice_setup.clone())
        .child(self.voice_indicator.clone())
        .children(self.confirm_dialog(cx))
        .child(self.toasts.clone())
        .child(self.announcer.clone())
        .children(self.quit_hint(&theme))
        // Painted last: closes the automation frame log's timing of this frame.
        .child(
            gpui_kit::canvas(
                |_, _, _| {},
                |_, _, window, _| {
                    crate::frames::frame_painted();
                    window.on_mouse_event(|_: &gpui_kit::MouseDownEvent, phase, _, _| {
                        if phase.capture() {
                            crate::ui::pressed();
                        }
                    });
                },
            )
            .absolute()
            .size_0(),
        )
    }
}

struct SidebarSheet {
    focus: gpui_kit::FocusHandle,
    restore: Option<gpui_kit::FocusHandle>,
}

struct PendingConfirmArgs {
    dialog: crate::dialog::Confirm,
    on_confirm: Box<ConfirmAction>,
}

/// A sidebar rail drag: where it started, the width it accepted last, and whether letting go
/// collapses the sidebar (`collapseOnResize`: dragged under a quarter of the minimum).
struct SidebarDrag {
    start_x: f32,
    start_width: f32,
    width: f32,
    collapse: bool,
    moved: bool,
}

/// The web's own key for it.
const SIDEBAR_OPEN_KEY: &str = "chat_thread_sidebar_open";

/// `SIDEBAR_COLLAPSE_DRAG_RATIO`.
const SIDEBAR_COLLAPSE_DRAG_RATIO: f32 = 0.75;

/// `confirmTerminalClose`: one terminal by name, or a count with every name listed.
fn terminal_close_dialog(labels: &[String]) -> crate::dialog::Confirm {
    if let [label] = labels {
        return crate::dialog::Confirm {
            title: tr!("Close terminal \"{label}\"?", label).into(),
            description: Some(t("This stops the running process and clears its history.").into()),
            ..Default::default()
        };
    }
    let names = labels
        .iter()
        .map(|label| format!("\"{label}\""))
        .collect::<Vec<_>>()
        .join(", ");
    crate::dialog::Confirm {
        title: tr!("Close {count} terminals?", count = labels.len()).into(),
        description: Some(
            tr!(
                "This stops their running processes and clears their histories: {labels}.",
                labels = names
            )
            .into(),
        ),
        ..Default::default()
    }
}
