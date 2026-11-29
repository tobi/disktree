//! The screens: explore, review, running and done.
//!
//! Each function is a pure reading of [`Disktree`], so what a screen shows is
//! always exactly what the state says — there is no second copy of anything to
//! keep in sync.

use disktree_core::classify::Category;
use disktree_core::insights::{Candidate, Finding, STALE_DAYS};
use disktree_core::path_style::PathStyle;
use disktree_core::removal::{Plan, RemovalMode, Target};
use disktree_core::size::human_bytes;
use disktree_core::tree::Metric;
use gpui_kit::base::CheckboxState;
use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Div, DragMoveEvent, ElementId,
    Focusable as _, FontWeight, InteractiveElement as _, IntoElement,
    KeyDownEvent, MouseDownEvent, ParentElement, Rems, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled, Window, anchored, deferred, div,
    pattern_slash, px, relative,
};
use gpui_omarchy::{
    ActiveTheme, ButtonVariant, ChoiceItem, Theme, alert_dialog, button,
    button_group, checkbox, dialog_button, dialog_description, dialog_popup,
    dialog_title, separator, with_tooltip,
};

use gpui_kit::prelude::FluentBuilder as _;

use crate::appearance;
use crate::palette;
use crate::state::{
    ColorMode, Crumb, Disktree, PANEL_REMS, Screen, panel_width,
};
use crate::treemap_view::{self, Mosaic};
use crate::ui::{icon, size, space, text};
use crate::widgets;

/// How many marks the review screen lists. Everything above the cap is still
/// removed; the list only stops being exhaustive, which it says out loud.
const LIST_LIMIT: usize = 1200;

/// The whole window.
pub fn root(
    app: &mut Disktree,
    window: &mut Window,
    cx: &mut Context<'_, Disktree>,
) -> Stateful<Div> {
    if app.volumes_open {
        app.prepare_picker_inputs(window, cx);
    }
    app.apply_focus(window, cx);
    let theme = cx.omarchy().clone();
    let body = match app.screen {
        Screen::Explore => explore(app, window, cx),
        Screen::Review => review(app, window, cx),
        Screen::Running => running(app, cx),
        Screen::Done => done(app, cx),
    };

    let mut root = div()
        .id("disktree-root")
        .debug_selector(|| "disktree-root".into())
        .track_focus(&app.focus)
        .key_context("Disktree")
        .on_action(cx.listener(|this, _: &crate::app_menu::Rescan, _, cx| {
            // Where `r` would: not behind the confirmation, and not under
            // the review list or a removal that is still running.
            if this.can_start_over() {
                this.refresh_scan(cx);
            }
        }))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::OpenFolder, _, cx| {
                if this.can_start_over() {
                    this.open_folder(cx);
                }
            },
        ))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::ShowInFinder, _, cx| {
                this.reveal_target(cx);
            },
        ))
        // Only where the history buttons are: the review screen has none.
        .on_action(cx.listener(|this, _: &crate::app_menu::GoBack, _, cx| {
            if this.screen == Screen::Explore {
                this.go_back(cx);
            }
        }))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::GoForward, _, cx| {
                if this.screen == Screen::Explore {
                    this.go_forward(cx);
                }
            },
        ))
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            if this.zoom_interface(event, window) {
                cx.notify();
                return;
            }
            if this.volumes_open {
                let editing = [&this.picker_host, &this.picker_path].into_iter()
                    .flatten().any(|input| input.read(cx).focus_handle(cx).is_focused(window));
                if editing && event.keystroke.key != "escape" { return; }
            }
            this.on_key_down(event, cx);
            this.apply_focus(window, cx);
        }))
        .relative()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme.background)
        .text_color(theme.foreground)
        .font_family(appearance::font(&theme))
        .text_size(text::BODY)
        .child(body);
    if let Some(tip) = cursor_tooltip(app, window, cx) {
        root = root.child(tip);
    }
    if app.show_help {
        root = root.child(help_overlay(app, cx));
    }
    if app.volumes_open {
        root = root.child(volumes_dialog(app, window, cx));
    }
    if app.confirm_open {
        root = root.child(delete_dialog(app, cx));
    }
    root
}

/// Discovery is lightweight; a separate, explicit action starts the walk.
fn volumes_dialog(
    app: &Disktree,
    window: &mut Window,
    cx: &mut Context<'_, Disktree>,
) -> impl IntoElement {
    let theme = cx.omarchy().clone();
    let entity = cx.entity().downgrade();
    let cancel = entity.clone();
    let source_ready = app.picker_source_matches(cx);
    let has_path = app.picker_has_path(cx);
    let can_scan = source_ready
        && !app.discovery.is_loading()
        && app.discovery.error().is_none()
        && (has_path || !app.volumes.is_empty());
    let show_locations = !app.picker_remote_tab
        || app.volumes_source.is_some()
        || !app.discovery.is_idle();

    let source_tabs = {
        let entity = entity.clone();
        button_group(
            "source-tabs",
            vec![
                ChoiceItem::new("source-local", "This computer"),
                ChoiceItem::new("source-remote", "SSH remote"),
            ],
            Some(usize::from(app.picker_remote_tab)),
            move |index, window, cx| {
                let _ = entity.update(cx, |this, cx| {
                    this.set_picker_tab(index == 1, window, cx);
                });
            },
            window,
            cx,
        )
        .debug_selector(|| "source-tabs".into())
        .w_full()
        .p(space::XXS)
    };

    let host = app
        .picker_host
        .as_ref()
        .expect("picker prepared before rendering");
    let path = app
        .picker_path
        .as_ref()
        .expect("picker prepared before rendering");

    let mut rows = div()
        .id("volume-rows")
        .debug_selector(|| "volume-rows".into())
        .flex()
        .flex_col()
        .max_h(size::SOURCE_LIST_HEIGHT)
        .overflow_y_scroll()
        .bg(theme.inset)
        .border_1()
        .border_color(theme.divider());
    match &app.discovery.phase {
        crate::state::discovery_machine::Phase::Loading { .. } => {
            if let Some(url) = app.auth_url.clone() {
                rows = rows.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(space::SM)
                        .p(space::MD)
                        .child(dialog_description(
                            "Waiting for Tailscale SSH approval in your browser…",
                            cx,
                        ))
                        .child(
                            div().flex().flex_row().child(
                                button(
                                    "source-auth-link",
                                    "Open login link",
                                    ButtonVariant::Outline,
                                    cx,
                                )
                                .on_click(move |_, _, cx| {
                                    cx.open_url(&url);
                                }),
                            ),
                        ),
                );
            } else {
                rows = rows.child(
                    div()
                        .p(space::MD)
                        .child(dialog_description("Listing mounts…", cx)),
                );
            }
        }
        crate::state::discovery_machine::Phase::Installing { host } => {
            rows = rows.child(div().p(space::MD).child(dialog_description(
                format!("Installing disktree-cli on {host}…"),
                cx,
            )));
        }
        crate::state::discovery_machine::Phase::Failed(error) => {
            if let Some(cmd) = disktree_core::remote::install_cli_command(error)
            {
                let host_name = app
                    .volumes_source
                    .clone()
                    .unwrap_or_else(|| "the server".to_owned());
                let install_host = app.volumes_source.clone();
                let install_cmd = cmd.clone();
                let copy_cmd = cmd.clone();
                rows = rows.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(space::SM)
                        .p(space::MD)
                        .child(
                            div().text_color(theme.foreground).child(format!(
                                "disktree-cli is not installed on {host_name}."
                            )),
                        )
                        .child(
                            div()
                                .p(space::SM)
                                .bg(theme.surface)
                                .border_1()
                                .border_color(theme.divider())
                                .font_family(theme.mono_font.clone())
                                .text_size(text::CAPTION)
                                .text_color(theme.secondary)
                                .child(cmd),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(space::SM)
                                .when_some(install_host, |row, host| {
                                    let label = format!("Install on {host}");
                                    let cmd = install_cmd.clone();
                                    row.child(
                                        button(
                                            "source-install-cli",
                                            label,
                                            ButtonVariant::Primary,
                                            cx,
                                        )
                                        .debug_selector(|| {
                                            "source-install-cli".into()
                                        })
                                        .on_click(cx.listener(
                                            move |this, _, _, cx| {
                                                this.install_remote_cli(
                                                    host.clone(),
                                                    cmd.clone(),
                                                    cx,
                                                );
                                            },
                                        )),
                                    )
                                })
                                .child(
                                    button(
                                        "source-copy-install",
                                        "Copy command",
                                        ButtonVariant::Outline,
                                        cx,
                                    )
                                    .debug_selector(|| {
                                        "source-copy-install".into()
                                    })
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            cx.write_to_clipboard(
                                                gpui_kit::ClipboardItem::new_string(
                                                    copy_cmd.clone(),
                                                ),
                                            );
                                            this.picker_error = None;
                                            this.notice = Some((
                                                "Copied remote install command"
                                                    .into(),
                                                gpui_omarchy::Status::Success,
                                            ));
                                            cx.notify();
                                        },
                                    )),
                                ),
                        ),
                );
            } else {
                rows = rows.child(
                    div()
                        .p(space::MD)
                        .text_color(theme.danger)
                        .child(error.clone()),
                );
            }
        }
        crate::state::discovery_machine::Phase::Idle
        | crate::state::discovery_machine::Phase::Ready
            if app.volumes.is_empty() =>
        {
            rows = rows.child(div().p(space::MD).child(dialog_description(
                "No mounts listed. Enter a folder path below.",
                cx,
            )));
        }
        crate::state::discovery_machine::Phase::Idle
        | crate::state::discovery_machine::Phase::Ready => {
            let count = app.volumes.len();
            for (index, volume) in app.volumes.iter().enumerate() {
                let highlighted = index == app.volume_highlight;
                let is_home =
                    volume.device.as_deref() == Some("Home directory");
                let primary = if is_home {
                    "Home".to_owned()
                } else {
                    volume.point.display().to_string()
                };
                let secondary = if is_home {
                    volume.point.display().to_string()
                } else {
                    volume.device.clone().unwrap_or_default()
                };
                let glyph = if is_home {
                    gpui_omarchy::IconName::FolderOpen
                } else {
                    gpui_omarchy::IconName::HardDrive
                };
                rows = rows.child(
                    div()
                        .id(ElementId::Name(format!("volume-{index}").into()))
                        .debug_selector(move || format!("volume-{index}"))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(space::SM)
                        .px(space::MD)
                        .py(space::SM)
                        .cursor_pointer()
                        .when(index + 1 < count, |row| {
                            row.border_b_1()
                                .border_color(theme.divider().opacity(0.45))
                        })
                        .when(highlighted, |row| {
                            row.bg(theme.accent.opacity(0.16))
                        })
                        .hover(|row| row.bg(theme.accent.opacity(0.1)))
                        .child(
                            gpui_omarchy::icon(glyph)
                                .size(icon::SM)
                                .text_color(if highlighted {
                                    theme.accent
                                } else {
                                    theme.secondary
                                })
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(text::BODY)
                                .font_weight(if highlighted {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if highlighted {
                                    theme.bright
                                } else {
                                    theme.foreground
                                })
                                .child(primary),
                        )
                        .when(!secondary.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(text::CAPTION)
                                    .text_color(theme.secondary)
                                    .child(secondary),
                            )
                        })
                        .on_click(cx.listener(
                            move |this, event: &ClickEvent, window, cx| {
                                this.volume_highlight = index;
                                if event.click_count() >= 2 {
                                    this.choose_volume(cx);
                                    this.apply_focus(window, cx);
                                } else {
                                    window.focus(&this.confirm_focus, cx);
                                    cx.notify();
                                }
                            },
                        )),
                );
            }
        }
    }

    let mut popup = dialog_popup(cx)
        .w_full()
        .gap(space::MD)
        .child(dialog_title("Open location", cx))
        .child(source_tabs);

    if app.picker_remote_tab {
        let connect_variant = if source_ready {
            ButtonVariant::Outline
        } else {
            ButtonVariant::Primary
        };
        popup = popup.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(space::SM)
                .child(
                    gpui_omarchy::input("source-host", host, window, cx)
                        .debug_selector(|| "source-host".into())
                        .flex_1(),
                )
                .child(
                    button("source-connect", "Connect", connect_variant, cx)
                        .debug_selector(|| "source-connect".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.connect_picker(cx);
                        })),
                ),
        );
        if !app.saved_ssh_hosts.is_empty() {
            let mut pills = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(space::XS);
            for (index, saved) in app.saved_ssh_hosts.iter().enumerate() {
                let active = app.volumes_source.as_deref()
                    == Some(saved.as_str())
                    && app.discovery.is_ready();
                let connect_host = saved.clone();
                let remove_host = saved.clone();
                pills = pills.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .bg(if active {
                            theme.accent.opacity(0.14)
                        } else {
                            theme.inset
                        })
                        .border_1()
                        .border_color(if active {
                            theme.accent
                        } else {
                            theme.control_border()
                        })
                        .child(
                            div()
                                .id(ElementId::Name(
                                    format!("saved-host-{index}").into(),
                                ))
                                .debug_selector(move || {
                                    format!("saved-host-{index}")
                                })
                                .px(space::SM)
                                .py(space::XXS)
                                .cursor_pointer()
                                .font_family(theme.mono_font.clone())
                                .text_size(text::CAPTION)
                                .text_color(if active {
                                    theme.bright
                                } else {
                                    theme.foreground
                                })
                                .hover(|row| row.bg(theme.accent.opacity(0.1)))
                                .child(saved.clone())
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.connect_saved_ssh_host(
                                            &connect_host,
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                        )
                        .child(
                            div()
                                .id(ElementId::Name(
                                    format!("saved-host-remove-{index}").into(),
                                ))
                                .px(space::XS)
                                .py(space::XXS)
                                .cursor_pointer()
                                .text_color(theme.secondary)
                                .hover(|row| {
                                    row.text_color(theme.danger)
                                        .bg(theme.danger.opacity(0.1))
                                })
                                .child(
                                    gpui_omarchy::icon(
                                        gpui_omarchy::IconName::Close,
                                    )
                                    .size(icon::SM),
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.remove_saved_ssh_host(
                                            &remove_host,
                                            cx,
                                        );
                                    },
                                )),
                        ),
                );
            }
            popup = popup.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(space::XS)
                    .child(widgets::eyebrow("Recent hosts", cx))
                    .child(pills),
            );
        }
    }

    if show_locations {
        let list_header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(widgets::eyebrow(
                if app.picker_remote_tab {
                    "Remote mounts"
                } else {
                    "Locations"
                },
                cx,
            ))
            .when_some(
                app.volumes_source.as_ref().filter(|_| {
                    app.picker_remote_tab && app.discovery.is_ready()
                }),
                |header, connected_host| {
                    header.child(
                        div()
                            .text_size(text::CAPTION)
                            .text_color(theme.secondary)
                            .child(format!("{connected_host} · read-only")),
                    )
                },
            );
        popup = popup.child(
            div()
                .flex()
                .flex_col()
                .gap(space::XS)
                .child(list_header)
                .child(rows),
        );
    } else {
        popup = popup.child(dialog_description(
            "Enter an SSH alias or user@host and connect to list its mounts. Remote scans are read-only.",
            cx,
        ));
    }

    if !app.picker_remote_tab || source_ready {
        popup =
            popup.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(space::XS)
                    .child(widgets::eyebrow("Folder path", cx))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(space::SM)
                            .child(
                                gpui_omarchy::input(
                                    "source-path",
                                    path,
                                    window,
                                    cx,
                                )
                                .debug_selector(|| "source-path".into())
                                .flex_1(),
                            )
                            .when(!app.picker_remote_tab, |row| {
                                row.child(
                                    button(
                                        "source-browse",
                                        "Browse…",
                                        ButtonVariant::Outline,
                                        cx,
                                    )
                                    .debug_selector(|| "source-browse".into())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.browse_local_folder(cx);
                                    })),
                                )
                            }),
                    ),
            );
    }

    popup = popup
        .children(app.picker_error.as_ref().map(|error| {
            div()
                .text_size(text::CAPTION)
                .text_color(theme.danger)
                .child(error.clone())
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(space::SM)
                .pt(space::XS)
                .child(
                    dialog_button(
                        "source-cancel",
                        "Cancel",
                        ButtonVariant::Secondary,
                        cx,
                    )
                    .on_click(cx.listener(
                        |this, _, window, cx| {
                            this.close_volumes(cx);
                            this.apply_focus(window, cx);
                        },
                    )),
                )
                .child(
                    dialog_button(
                        "source-scan",
                        "Scan",
                        ButtonVariant::Primary,
                        cx,
                    )
                    .disabled(!can_scan)
                    .on_click(cx.listener(
                        |this, _, window, cx| {
                            this.accept_picker(cx);
                            this.apply_focus(window, cx);
                        },
                    )),
                ),
        );

    let popup = div()
        .id("source-picker-scroll")
        .debug_selector(|| "source-picker".into())
        .w(size::SOURCE_PICKER)
        .max_w(Rems(
            window.viewport_size().width.as_f32() / app.rem
                * size::SOURCE_VIEWPORT_FRACTION,
        ))
        .max_h(Rems(
            window.viewport_size().height.as_f32() / app.rem
                * size::SOURCE_VIEWPORT_FRACTION,
        ))
        .overflow_y_scroll()
        .child(popup);
    let centred = centred_popup(popup, {
        let close = cancel.clone();
        move |_, window, cx| {
            let _ = close.update(cx, |this, cx| {
                this.close_volumes(cx);
                this.apply_focus(window, cx);
            });
        }
    });
    let accept = entity;
    alert_dialog(&app.confirm_focus, cx)
        .open(true)
        .on_ok(move |_, window, cx| {
            let _ = accept.update(cx, |this, cx| {
                let host_focused =
                    this.picker_host.as_ref().is_some_and(|input| {
                        input.read(cx).focus_handle(cx).is_focused(window)
                    });
                let path_focused =
                    this.picker_path.as_ref().is_some_and(|input| {
                        input.read(cx).focus_handle(cx).is_focused(window)
                    });
                if this.volumes_open {
                    if host_focused {
                        this.connect_picker(cx);
                    } else if path_focused {
                        this.choose_picker_path(cx);
                    } else {
                        this.accept_picker(cx);
                    }
                }
                this.apply_focus(window, cx);
            });
            false
        })
        .on_cancel(move |_, window, cx| {
            let _ = cancel.update(cx, |this, cx| {
                this.close_volumes(cx);
                this.apply_focus(window, cx);
            });
            false
        })
        .popup(centred)
}

/// Put a dialog's popup in the middle of the window, and close it when a
/// click lands outside it.
///
/// The base dialog hosts its popup as an ordinary child of a full-window box,
/// so a popup lands in the top-left corner unless something centres it. That
/// something ends up in front of the backdrop, which is what used to receive
/// the click that dismisses a dialog, so the click is taken here instead. The
/// card stops a mouse-down from reaching this wrapper, so a click on the
/// dialog itself stays the dialog's own.
fn centred_popup(
    card: impl IntoElement,
    on_outside: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id("dialog-outside")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        // Any button, as the backdrop took them: a right-click outside closes
        // the dialog too.
        .on_any_mouse_down(move |event, window, cx| {
            cx.stop_propagation();
            on_outside(event, window, cx);
        })
        .child(
            div()
                .id("dialog-card")
                .on_any_mouse_down(
                    |_: &MouseDownEvent, _: &mut Window, cx: &mut App| {
                        cx.stop_propagation();
                    },
                )
                .child(card),
        )
}

/// A page over the dimmed window: the keys, for one. A press outside the
/// card closes it, as Escape does; one on the card is the card's own, and
/// nothing reaches the screen behind either way.
fn modal(
    id: &'static str,
    theme: &Theme,
    card: impl IntoElement,
    close: fn(&mut Disktree, &mut Context<'_, Disktree>),
    cx: &Context<'_, Disktree>,
) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme.background.opacity(0.86))
        .on_any_mouse_down(cx.listener(
            move |this, _: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                close(this, cx);
                window.focus(&this.focus, cx);
            },
        ))
        .child(
            div()
                .id(ElementId::Name(format!("{id}-card").into()))
                .debug_selector(move || format!("{id}-card"))
                .on_any_mouse_down(
                    |_: &MouseDownEvent, _: &mut Window, cx: &mut App| {
                        cx.stop_propagation();
                    },
                )
                .child(card),
        )
}

/// A page's heading with the way out of it at the far end, for a hand on
/// the mouse; Escape and a press outside do the same.
fn page_header(
    id: &'static str,
    glyph: gpui_omarchy::IconName,
    title: &'static str,
    close: fn(&mut Disktree, &mut Context<'_, Disktree>),
    cx: &Context<'_, Disktree>,
) -> Div {
    let theme = cx.omarchy();
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .child(
            gpui_omarchy::icon(glyph)
                .size(icon::MD)
                .text_color(theme.accent),
        )
        .child(
            div()
                .text_size(text::TITLE)
                .font_weight(FontWeight::BOLD)
                .text_color(theme.bright)
                .child(title),
        )
        .child(div().flex_1())
        .child(
            button(id, "Close", ButtonVariant::Secondary, cx)
                .debug_selector(move || id.into())
                .tab_stop(false)
                .on_click(cx.listener(move |this, _, window, cx| {
                    close(this, cx);
                    window.focus(&this.focus, cx);
                })),
        )
}

/// The one question disktree asks: a permanent deletion cannot be undone, so
/// it is an alert dialog that names what goes and what comes back. The trash is
/// reversible and needs no dialog.
fn delete_dialog(
    app: &Disktree,
    cx: &mut Context<'_, Disktree>,
) -> impl IntoElement {
    let plan = app.plan();
    let title = match plan.targets.as_slice() {
        [only] => format!(
            "Delete \u{201c}{}\u{201d} permanently?",
            short_name(&only.path, app.path_style())
        ),
        targets => format!("Delete {} items permanently?", targets.len()),
    };
    let body = format!(
        "This frees {}. Deleted files can\u{2019}t be recovered; move them to the trash if you might need them again.",
        human_bytes(plan.bytes())
    );
    let confirm = cx.entity().downgrade();
    let cancel = confirm.clone();
    let actions = div()
        .flex()
        .flex_row()
        .justify_end()
        .gap(space::SM)
        .child(
            dialog_button(
                "delete-cancel",
                "Cancel",
                ButtonVariant::Secondary,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.cancel_delete(cx);
                this.apply_focus(window, cx);
            })),
        )
        .child(
            dialog_button(
                "delete-confirm",
                "Delete",
                ButtonVariant::Danger,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.confirm_delete(cx);
                this.apply_focus(window, cx);
            })),
        );
    let popup = dialog_popup(cx)
        .child(dialog_title(title, cx))
        .child(dialog_description(body, cx))
        .child(actions);
    // Built before the chain below, which moves `cancel` into its own
    // handler for Escape.
    let centred = centred_popup(popup, {
        let close = cancel.clone();
        move |_, window, cx| {
            let _ = close.update(cx, |this, cx| {
                this.cancel_delete(cx);
                this.apply_focus(window, cx);
            });
        }
    });
    alert_dialog(&app.confirm_focus, cx)
        .open(true)
        .on_ok(move |_, window, cx| {
            let _ = confirm.update(cx, |this, cx| {
                this.confirm_delete(cx);
                this.apply_focus(window, cx);
            });
            false
        })
        .on_cancel(move |_, window, cx| {
            let _ = cancel.update(cx, |this, cx| {
                this.cancel_delete(cx);
                this.apply_focus(window, cx);
            });
            false
        })
        .popup(centred)
}

// ── explore ─────────────────────────────────────────────────────────────

fn explore(
    app: &mut Disktree,
    window: &mut Window,
    cx: &mut Context<'_, Disktree>,
) -> Div {
    let theme = cx.omarchy().clone();
    if app.awaiting_root {
        return div()
            .debug_selector(|| "choose-root-idle".into())
            .flex()
            .flex_col()
            .flex_1()
            .items_center()
            .justify_center()
            .gap(space::LG)
            .p(space::XXL)
            .child(
                div()
                    .text_size(text::HEADING)
                    .child("Choose a source. Then choose a root."),
            )
            .child(div().text_color(theme.secondary).child(
                "Local or SSH · one mount at a time · no background scan",
            ))
            .child(
                button(
                    "choose-source",
                    "Choose source…",
                    ButtonVariant::Primary,
                    cx,
                )
                .on_click(cx.listener(
                    |this, _, window, cx| {
                        this.open_volumes(cx);
                        this.apply_focus(window, cx);
                    },
                )),
            );
    }
    let mosaic: Mosaic = app.prepare();
    app.tick_freshness_fades(window);
    let width_rems = window.viewport_size().width.as_f32() / app.rem;
    // The panel is where the selection, the marks and the disk live; it
    // only gives way when the mosaic would be too narrow to read.
    let panel = (app.show_selection || app.is_indexing())
        && width_rems >= PANEL_SHOWN_REMS;
    if panel && let Some(path) = selection_checkout(app) {
        app.ensure_git(&path, cx);
    }

    let viewport = if app.tree().is_none() {
        // The first walk of a home directory takes long enough that an
        // empty viewport would look broken; count the work instead.
        if app.scan_error.is_none()
            && let Some(preview) = &app.scan_preview
        {
            treemap_view::preview(preview, app, window, cx).into_any_element()
        } else {
            scanning_panel(app, &theme, cx).into_any_element()
        }
    } else {
        treemap_view::mosaic(mosaic, app, window, cx).into_any_element()
    };

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(top_bar(app, &theme, window, cx))
        .child(
            div()
                .id("explore-body")
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                // The panel's handle starts the drag; the width follows the
                // pointer from here, wherever it goes in the window.
                .on_drag_move(cx.listener(
                    |this, event: &DragMoveEvent<PanelDrag>, window, cx| {
                        this.panel_rems = panel_width(
                            event.event.position.x.as_f32(),
                            window.viewport_size().width.as_f32(),
                            this.rem,
                        );
                        cx.notify();
                    },
                ))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .child(trail_and_legend(app, &theme, window, cx))
                        .child(
                            div()
                                .flex()
                                .flex_1()
                                .min_h_0()
                                .px(space::LG)
                                .pb(space::SM)
                                .child(viewport),
                        ),
                )
                .children(panel.then(|| side_panel(app, &theme, cx))),
        )
        .children((app.is_indexing() && !panel).then(|| {
            div()
                .px(space::LG)
                .py(space::SM)
                .child(indexing_compact(app, &theme, cx))
        }))
        .child(key_bar(app, &theme, cx))
}

/// The selection, when it is a checkout git can say something about.
fn selection_checkout(app: &Disktree) -> Option<std::path::PathBuf> {
    if app.remote.is_some() {
        return None;
    }
    let target = app.action_target()?;
    let node = app.node_at(&target)?;
    if !node.is_dir() {
        return None;
    }
    let path = app.path_at(&target)?;
    crate::git::is_checkout(&path).then_some(path)
}

/// Width, in rem, below which the side panel gives the mosaic its room.
const PANEL_SHOWN_REMS: f32 = 52.0;

/// What the panel handle drags. The width itself lives in the app state.
#[derive(Clone, Copy, Debug)]
struct PanelDrag;

/// A drag needs a view to draw under the pointer; resizing draws nothing.
struct NoGhost;

impl gpui_kit::Render for NoGhost {
    fn render(
        &mut self,
        _: &mut Window,
        _: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        div()
    }
}

// ── top bar ─────────────────────────────────────────────────────────────

/// The app, what the whole scan found, and the controls that decide what
/// is measured, on the edge they own.
fn top_bar(
    app: &Disktree,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<'_, Disktree>,
) -> Div {
    let source_button = {
        let (glyph, label, variant, icon_color) =
            if let Some(host) = &app.remote {
                (
                    gpui_omarchy::IconName::Globe,
                    Some(host.clone()),
                    ButtonVariant::Primary,
                    theme.accent,
                )
            } else {
                (
                    gpui_omarchy::IconName::FolderOpen,
                    None,
                    ButtonVariant::Outline,
                    theme.secondary,
                )
            };
        with_tooltip(
            button("choose-source", "", variant, cx)
                .debug_selector(|| "choose-source".into())
                .tab_stop(false)
                .flex_shrink_0()
                .px(space::XS)
                .py(space::XS)
                .gap(space::XS)
                .child(
                    gpui_omarchy::icon(glyph)
                        .size(icon::SM)
                        .text_color(icon_color),
                )
                .when_some(label, |btn, host| {
                    btn.child(
                        div().max_w(size::KEY_LANE).truncate().child(host),
                    )
                })
                .child(
                    gpui_omarchy::icon(gpui_omarchy::IconName::ChevronsUpDown)
                        .size(icon::SM)
                        .text_color(theme.secondary),
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_volumes(cx);
                    this.apply_focus(window, cx);
                })),
            "Open folder, disk or SSH remote · v",
        )
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .px(space::LG)
        .py(space::MD)
        .border_b_1()
        .border_color(theme.divider())
        .child(logo(theme))
        .child(source_button)
        // Where you are is navigation, and it belongs to the whole window.
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .child(trail(app, theme, cx)),
        )
        .child(view_settings(app, window, cx))
}

/// The trail, from `/`. Above the scanned root, a crumb widens the scan;
/// in the tree, it goes there, and its ▾ lists its siblings to jump to.
/// A deep trail keeps its first two steps and its last four.
fn trail(app: &Disktree, theme: &Theme, cx: &Context<'_, Disktree>) -> Div {
    let steps = app.breadcrumbs();
    let last = steps.len().saturating_sub(1);
    let widening_target = app.widening_target();
    let hidden = if steps.len() > TRAIL_STEPS {
        2..steps.len() - (TRAIL_STEPS - 3)
    } else {
        0..0
    };
    // Short of room, the trail gives up its start, never the crumb you are
    // in and its menu: content packed to the end overflows to the left.
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(space::XXS)
        .min_w_0()
        .overflow_hidden();
    for (index, (label, step)) in steps.into_iter().enumerate() {
        if hidden.contains(&index) {
            if index == hidden.start {
                row =
                    row.child(separator_glyph(theme, app.path_style())).child(
                        div()
                            .px(space::XS)
                            .text_color(theme.secondary.opacity(0.6))
                            .child("…"),
                    );
            }
            continue;
        }
        // The root is its own separator: "/" then "home", not "/ / home".
        if index > 1 {
            row = row.child(separator_glyph(theme, app.path_style()));
        }
        let id = ElementId::Name(SharedString::from(format!("crumb-{index}")));
        let crumb = match step {
            Crumb::Above(path) => {
                let pending = widening_target == Some(path.as_path());
                with_tooltip(
                    widgets::crumb(id, label, false, cx)
                        .text_color(if pending {
                            palette::highlight(theme)
                        } else {
                            theme.secondary.opacity(0.7)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.widen_to(path.clone(), cx);
                        })),
                    "Scan from here · what is below is reused",
                )
                .into_any_element()
            }
            Crumb::Tree(path) => {
                tree_crumb(app, theme, id, label, path, index == last, cx)
            }
        };
        row = row.child(crumb);
    }
    row
}

/// Steps a trail shows before it folds its middle into an ellipsis.
const TRAIL_STEPS: usize = 7;

/// The scanned machine's path separator, so the trail reads like the paths
/// shown elsewhere: `/` here and on SSH hosts, `\` on Windows.
fn separator_glyph(theme: &Theme, style: PathStyle) -> Div {
    div()
        .text_color(theme.secondary.opacity(0.5))
        .text_size(text::BODY)
        .child(style.separator().to_string())
}

/// A crumb in the tree. Its label goes there (the current one opens the
/// menu instead, being there already); its ▾ opens the sibling menu.
fn tree_crumb(
    app: &Disktree,
    theme: &Theme,
    id: ElementId,
    label: String,
    path: Vec<usize>,
    current: bool,
    cx: &Context<'_, Disktree>,
) -> gpui_kit::AnyElement {
    let Some((&index, parent)) = path.split_last() else {
        // The scanned root: no siblings in the tree to offer.
        return widgets::crumb(id, label, current, cx)
            .on_click(
                cx.listener(move |this, _, _, cx| this.go_to(Vec::new(), cx)),
            )
            .into_any_element();
    };
    let parent = parent.to_vec();
    let open = app
        .crumb_menu
        .as_ref()
        .is_some_and(|menu| menu.parent == parent && menu.current == index);
    let chevron_path = path.clone();
    let label_path = path;
    let chip = div()
        .flex()
        .flex_row()
        .items_center()
        .when(current || open, |this| this.bg(theme.hover_fill()))
        .child(widgets::crumb(id.clone(), label, current, cx).on_click(
            cx.listener(move |this, _, _, cx| {
                if current {
                    this.open_crumb_menu(&label_path, cx);
                } else {
                    this.go_to(label_path.clone(), cx);
                }
            }),
        ))
        .child(
            div()
                .id(ElementId::Name(format!("{id}-menu").into()))
                .debug_selector({
                    let name = format!("{id}-menu");
                    move || name
                })
                .px(space::XS)
                .py(space::XXS)
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .hover(|style| {
                    style.bg(theme.hover_fill()).text_color(theme.bright)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.crumb_menu.is_some() {
                        this.crumb_menu = None;
                        cx.notify();
                    } else {
                        this.open_crumb_menu(&chevron_path, cx);
                    }
                }))
                .child("▾"),
        );
    div()
        .flex()
        .flex_col()
        .child(chip)
        .when(open, |this| {
            this.child(
                deferred(
                    anchored()
                        .snap_to_window_with_margin(px(8.))
                        .offset(gpui_kit::point(px(0.), px(4.)))
                        .child(sibling_menu(app, theme, &parent, cx)),
                )
                .with_priority(2),
            )
        })
        .into_any_element()
}

/// The siblings of a crumb, largest first, with a share bar in each one's
/// colour and its size: a sideways jump without going up first.
fn sibling_menu(
    app: &Disktree,
    theme: &Theme,
    parent: &[usize],
    cx: &Context<'_, Disktree>,
) -> impl IntoElement {
    let (rows, more) = app.siblings(parent);
    let menu = app.crumb_menu.clone();
    let largest = rows.first().map_or(1, |row| row.value.max(1));
    let parent_name = app.node_at(parent).map_or_else(String::new, |node| {
        if parent.is_empty() {
            app.display_path(&app.root_path)
        } else {
            node.name.to_string()
        }
    });
    let metric = app.options.metric;
    let mut panel = div()
        .id("sibling-menu")
        .debug_selector(|| "sibling-menu".into())
        .occlude()
        .flex()
        .flex_col()
        .w(size::SIBLING_MENU)
        .max_h(size::SIBLING_MENU_HEIGHT)
        .overflow_y_scroll()
        .p(space::XS)
        .bg(theme.surface)
        .border_1()
        .border_color(theme.control_border())
        .shadow_lg()
        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
            this.crumb_menu = None;
            cx.notify();
        }))
        .child(
            div()
                .px(space::SM)
                .py(space::XS)
                .text_size(text::CAPTION)
                .text_color(theme.secondary.opacity(0.8))
                .child(format!("Siblings in {parent_name}")),
        );
    for (row_index, row) in rows.into_iter().enumerate() {
        let current =
            menu.as_ref().is_some_and(|menu| menu.current == row.index);
        let highlighted = menu
            .as_ref()
            .is_some_and(|menu| menu.highlighted == row_index);
        let parent = parent.to_vec();
        let accent = palette::category_accent(theme, row.category);
        let value = match metric {
            Metric::Bytes => human_bytes(row.value),
            Metric::Files => widgets::human_count(row.value),
        };
        panel = panel.child(
            div()
                .id(ElementId::Name(format!("sibling-{row_index}").into()))
                .flex()
                .flex_row()
                .items_center()
                .gap(space::MD)
                .px(space::SM)
                .py(space::XS)
                .when(highlighted, |this| this.bg(theme.hover_fill()))
                .hover(|style| style.bg(theme.hover_fill()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.choose_sibling(&parent, row.index, cx);
                    window.focus(&this.focus, cx);
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(text::BODY)
                        .text_color(if row.is_dir {
                            theme.bright
                        } else {
                            theme.foreground
                        })
                        .when(current, |this| {
                            this.font_weight(FontWeight::BOLD)
                        })
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(row.name),
                )
                .child(div().flex_shrink_0().w(size::ROW_BAR).child(
                    widgets::bar(row.value as f32 / largest as f32, accent, cx),
                ))
                .child(
                    div()
                        .flex_shrink_0()
                        .w(size::SIZE_LANE)
                        .flex()
                        .justify_end()
                        .text_size(text::BODY)
                        .text_color(theme.secondary)
                        .child(value),
                ),
        );
    }
    if more > 0 {
        panel = panel.child(
            div()
                .px(space::SM)
                .py(space::XS)
                .text_size(text::CAPTION)
                .text_color(theme.secondary.opacity(0.7))
                .child(format!("+{more} smaller")),
        );
    }
    panel
}

/// Four tiles in category colours, and the name.
fn logo(theme: &Theme) -> Div {
    let tile = |category| {
        div()
            .size(space::SM)
            .bg(palette::category_accent(theme, category))
    };
    let column = |top, bottom| {
        div()
            .flex()
            .flex_col()
            .gap(space::XXS)
            .child(tile(top))
            .child(tile(bottom))
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .flex_shrink_0()
        .child(
            div()
                .flex()
                .flex_row()
                .gap(space::XXS)
                .child(column(Category::Code, Category::Synced))
                .child(column(Category::AgentScratch, Category::Toolchain)),
        )
        .child(
            div()
                .text_size(text::HEADING)
                .font_weight(FontWeight::BOLD)
                .text_color(theme.bright)
                .child("disktree"),
        )
}

/// How the mosaic is measured and drawn, as real controls with visible state.
///
/// Every control hands the keyboard straight back to the treemap: arrows,
/// Space and Enter belong to the tiles, and a settings click must not quietly
/// capture them.
fn view_settings(
    app: &Disktree,
    window: &mut Window,
    cx: &mut Context<'_, Disktree>,
) -> Div {
    let focus = app.focus.clone();
    let entity = cx.entity().downgrade();

    let mode = {
        let entity = entity.clone();
        let focus = focus.clone();
        button_group(
            "mode",
            vec![
                ChoiceItem::new("size", "Size"),
                ChoiceItem::new("files", "Files"),
                ChoiceItem::new("age", "Age"),
            ],
            Some(app.mode_index()),
            move |index, window, cx| {
                let _ = entity.update(cx, |this, cx| this.set_mode(index, cx));
                window.focus(&focus, cx);
            },
            window,
            cx,
        )
        .w(size::RANKING_CHOICE)
        // Tighter than a standalone group, so the segmented control shares
        // the checkboxes' height and centre line.
        .p(space::XXS)
    };

    let check = |on: bool| {
        if on {
            CheckboxState::Checked
        } else {
            CheckboxState::Unchecked
        }
    };
    let hidden = {
        checkbox(
            "hidden",
            "Hidden files",
            check(app.options.include_hidden),
            cx,
        )
        .tab_stop(false)
        .on_change(move |_, _, window, cx| {
            let _ = entity.update(cx, |this, cx| {
                this.toggle_hidden(cx);
            });
            window.focus(&focus, cx);
        })
    };

    let theme = cx.omarchy().clone();
    // Back and forward through the directories visited, beside the choices
    // that change how the one on screen is drawn.
    let travel = |id: &'static str,
                  label: &'static str,
                  enabled: bool,
                  back: bool,
                  go: fn(&mut Disktree, &mut Context<'_, Disktree>),
                  cx: &mut Context<'_, Disktree>| {
        let shown = app.history_hover == Some(back);
        div()
            .id(ElementId::Name(format!("{id}-hover").into()))
            .debug_selector(move || id.into())
            .relative()
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                // Leaving one button can be reported after entering the
                // other; only the button that owns the card takes it away.
                if *hovered {
                    this.history_hover = Some(back);
                } else if this.history_hover == Some(back) {
                    this.history_hover = None;
                }
                cx.notify();
            }))
            .child(
                button(id, label, ButtonVariant::Secondary, cx)
                    .tab_stop(false)
                    .disabled(!enabled)
                    // Borderless: glyphs on the bar, not controls in a
                    // frame. Hover keeps the fill but not the outline it
                    // would add.
                    .hover(|style| {
                        style
                            .bg(theme.hover_fill())
                            .border_color(theme.foreground.opacity(0.))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        go(this, cx);
                        window.focus(&this.focus, cx);
                    })),
            )
            .when(shown, |this| {
                // Anchored to a holder pinned at the button's bottom edge, so
                // the card hangs below it and never covers it; deferred so it
                // paints over the mosaic.
                this.child(
                    div().absolute().top_full().left_0().child(
                        deferred(
                            anchored()
                                .snap_to_window_with_margin(px(8.))
                                .offset(gpui_kit::point(px(0.), px(4.)))
                                .child(history_card(app, back, cx)),
                        )
                        .with_priority(2),
                    ),
                )
            })
    };
    let history = div()
        .flex()
        .flex_row()
        .items_center()
        .child(travel(
            "history-back",
            "<",
            app.can_go_back(),
            true,
            Disktree::go_back,
            cx,
        ))
        .child(travel(
            "history-forward",
            ">",
            app.can_go_forward(),
            false,
            Disktree::go_forward,
            cx,
        ));

    let depth = app.layout_options.max_depth;
    let stepper = |id: &'static str,
                   label: &'static str,
                   step: i32,
                   cx: &mut Context<'_, Disktree>| {
        button(id, label, ButtonVariant::Secondary, cx)
            .tab_stop(false)
            .disabled(if step < 0 { depth <= 1 } else { depth >= 6 })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.adjust_depth(step, cx);
                window.focus(&this.focus, cx);
            }))
    };
    let depth_control = with_tooltip(
        div()
            .id("depth")
            .flex()
            .flex_row()
            .items_center()
            .border_1()
            .border_color(theme.control_border())
            .child(
                div()
                    .px(space::SM)
                    .text_size(text::BODY)
                    .text_color(theme.foreground)
                    .child(format!("Depth {depth}")),
            )
            .child(stepper("depth-less", "\u{2212}", -1, cx))
            .child(stepper("depth-more", "+", 1, cx)),
        "Levels drawn at once \u{00b7} [ and ]",
    );

    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .flex_shrink_0()
        .child(history)
        .child(mode)
        .child(hidden)
        .child(depth_control)
}

// ── trail and legend ────────────────────────────────────────────────────

/// Where you are, as a clickable trail, and what the colours mean, on one
/// row over the mosaic.
fn trail_and_legend(
    app: &Disktree,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<'_, Disktree>,
) -> Div {
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::LG)
        .px(space::LG)
        .py(space::SM)
        .child(scan_totals(app, theme))
        .child(filter_control(app, theme, window, cx));
    // The menu's choices are not typed, so they do not open the field.
    if app.find.is_visible()
        && (app.find.is_editing() || !app.find.query().is_empty())
    {
        row = row.child(find_field(app, theme));
    }
    row.child(div().flex_1()).child(legend(app, theme, cx))
}

/// How many things the Filter menu asks for, in words: read in its
/// heading, and on its button while the menu is shut.
fn filter_status(app: &Disktree) -> String {
    match app.filter_count() {
        0 => "No filter on".into(),
        1 => "1 filter on".into(),
        many => format!("{many} filters on"),
    }
}

/// A section of the Filter menu: what it is, then what it does, in words
/// at reading size rather than as a small capital label.
fn menu_heading(title: &'static str, hint: &'static str, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(space::XXS)
        .child(
            div()
                .text_size(text::TITLE)
                .font_weight(FontWeight::BOLD)
                .text_color(theme.bright)
                .child(title),
        )
        .child(
            div()
                .text_size(text::BODY)
                .text_color(theme.secondary)
                .child(hint),
        )
}

/// Two ways to narrow the mosaic, each its own button. **Filter** is what
/// can be picked: kinds of data, any number of them, and a least and a
/// most size for files. **Name** is what has to be typed, and opens the
/// field `/` opens. They combine, and neither shows the other's words.
///
/// The menu is laid out to the four POUR principles. Perceivable: nothing
/// is smaller than body text, and a state is never colour alone — a tick,
/// a weight, an icon or a word goes with it. Operable: every control is a
/// tab stop at least [`size::TARGET`] tall, and Tab walks them. To be
/// understood: each field is labelled above, an empty one says "No limit",
/// the filter is read back as a sentence, and an error sits by its field
/// and says the way out. Robust: the controls are the toolkit's own, so
/// each carries a role, a name and a state.
fn filter_control(
    app: &Disktree,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<'_, Disktree>,
) -> Div {
    use gpui_omarchy::{IconName, Status};

    let highlight = palette::highlight(theme);
    let chosen = app.filter_chosen();
    let toggle =
        button("filter-button", "Filter", ButtonVariant::Secondary, cx)
            .tab_stop(false)
            .when(chosen, |toggle| {
                // The count is there to read with the menu shut.
                toggle.border_color(highlight).child(
                    div()
                        .debug_selector(|| "filter-summary".into())
                        .px(space::XS)
                        .bg(highlight.opacity(0.2))
                        .text_color(theme.bright)
                        .font_weight(FontWeight::BOLD)
                        .child(format!("{} on", app.filter_count())),
                )
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.toggle_filter_menu(window, cx);
                this.apply_focus(window, cx);
            }));
    let name = button("filter-name", "Name", ButtonVariant::Secondary, cx)
        .tab_stop(false)
        .when(!app.find.query().is_empty(), |name| {
            name.border_color(highlight)
        })
        .on_click(cx.listener(|this, _, window, cx| {
            this.filter_menu = false;
            this.step_find(crate::state::find_machine::Event::Open, cx);
            cx.notify();
            window.focus(&this.focus, cx);
        }));
    let holder = div()
        .id("filter-control")
        .debug_selector(|| "filter-control".into())
        .relative()
        .flex_shrink_0()
        .child(toggle);
    let buttons = |holder: Stateful<Div>| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(space::SM)
            .flex_shrink_0()
            .child(holder)
            .child(
                div()
                    .id("filter-name-holder")
                    .debug_selector(|| "filter-name".into())
                    .child(name),
            )
    };
    let Some((least, most)) =
        app.size_inputs.clone().filter(|_| app.filter_menu)
    else {
        return buttons(holder);
    };

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap(space::XXS)
                .child(
                    div()
                        .text_size(text::TITLE)
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme.bright)
                        .child("Filter"),
                )
                .child(
                    div()
                        .debug_selector(|| "filter-status".into())
                        .text_size(text::BODY)
                        .text_color(theme.secondary)
                        .child(filter_status(app)),
                ),
        )
        .child(
            gpui_omarchy::icon_button(
                "filter-done",
                IconName::Close,
                "Close the Filter menu",
                ButtonVariant::Outline,
                cx,
            )
            .debug_selector(|| "filter-done".into())
            .size(size::TARGET)
            .on_click(cx.listener(|this, _, window, cx| {
                this.close_filter_menu(cx);
                this.apply_focus(window, cx);
            })),
        );

    let entity = cx.entity().downgrade();
    let mut kinds = div().flex().flex_col().child(
        menu_heading("Kind", "Show files of any ticked kind", theme)
            .pb(space::XS),
    );
    for category in Category::LEGEND {
        let on = app.filter_kinds.contains(&category);
        let id = format!(
            "filter-kind-{}",
            disktree_core::filter::kind_key(category)
        );
        let entity = entity.clone();
        kinds = kinds.child(
            div()
                .debug_selector({
                    let id = id.clone();
                    move || id
                })
                .child(
                    // The toolkit's tick box: a checkbox by role, named
                    // for its kind, focusable, and ticked with Space. The
                    // whole row is the target, not the box alone.
                    checkbox(
                        ElementId::Name(id.into()),
                        "",
                        if on {
                            CheckboxState::Checked
                        } else {
                            CheckboxState::Unchecked
                        },
                        cx,
                    )
                    .accessibility_label(category.label())
                    .w_full()
                    .min_h(size::TARGET)
                    .text_size(text::TITLE)
                    // Ticked is said by the tick and by weight; the
                    // swatch only echoes the legend.
                    .when(on, |row| {
                        row.font_weight(FontWeight::BOLD)
                            .text_color(theme.bright)
                    })
                    .child(widgets::swatch(palette::category_accent(
                        theme, category,
                    )))
                    .child(category.label())
                    .on_change(move |_, _, _, cx| {
                        let _ = entity.update(cx, |this, cx| {
                            this.toggle_filter_kind(category, cx);
                        });
                    }),
                ),
        );
    }

    let warning = widgets::alert_color(Status::Warning, cx);
    // Min and Max on one line, read left to right as the range is said:
    // "from 500 MiB to 4 GiB". Each is named above its field, and has its
    // unit in a dropdown beside it and a cross in it that empties it.
    let mut sides = div().flex().flex_row().items_start().gap(space::MD);
    for (side, (label, hint, id, input)) in [
        ("Min size", "at least", "filter-least", &least),
        ("Max size", "at most", "filter-most", &most),
    ]
    .into_iter()
    .enumerate()
    {
        let wrong = app.size_error.as_ref().is_some_and(|(at, _)| *at == side);
        let mut editor = gpui_omarchy::input(
            ElementId::Name(format!("{id}-input").into()),
            input,
            window,
            cx,
        )
        // A set height, so the cross turning up does not move the row.
        .h(size::TARGET)
        .py(space::NONE);
        if !input.read(cx).value().is_empty() {
            editor = editor.suffix(
                gpui_omarchy::icon_button(
                    ElementId::Name(format!("{id}-clear").into()),
                    IconName::Close,
                    format!("Clear the {}", label.to_lowercase()),
                    ButtonVariant::Secondary,
                    cx,
                )
                .debug_selector(move || format!("{id}-clear"))
                .p(space::XS)
                .on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.clear_size(side, window, cx);
                    },
                )),
            );
        }
        let field = div()
            .id(id)
            .debug_selector(move || id.into())
            .flex_1()
            .min_w_0()
            // Always a border, so one that turns up for an error moves
            // nothing.
            .border_1()
            .border_color(if wrong {
                warning
            } else {
                theme.foreground.opacity(0.)
            })
            .child(editor);
        let unit = app.unit_selects.as_ref().map(|selects| {
            div()
                .debug_selector(move || format!("filter-unit-{side}"))
                .w(size::UNIT_SELECT)
                .flex_shrink_0()
                .child(gpui_omarchy::select(
                    ElementId::Name(
                        format!("filter-unit-{side}-select").into(),
                    ),
                    &selects[side],
                    window,
                    cx,
                ))
        });
        sides = sides.child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(space::XS)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(space::SM)
                        .child(
                            div()
                                .text_size(text::TITLE)
                                .text_color(theme.bright)
                                .child(label),
                        )
                        .child(
                            div()
                                .text_size(text::BODY)
                                .text_color(theme.secondary)
                                .child(hint),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(space::XS)
                        .child(field)
                        .children(unit),
                ),
        );
    }
    // Under both, since the row is shared: the sentence names the field.
    // An icon and words, not a red edge alone.
    let sizes = div()
        .flex()
        .flex_col()
        .gap(space::XS)
        .child(sides)
        .children(app.size_error.as_ref().map(|(_, why)| {
            div()
                .debug_selector(|| "filter-size-error".into())
                .flex()
                .flex_row()
                .items_center()
                .gap(space::XS)
                .text_size(text::BODY)
                .text_color(warning)
                .child(
                    gpui_omarchy::icon(IconName::TriangleAlert)
                        .size(icon::SM)
                        .text_color(warning),
                )
                .child(why.clone())
        }));

    let summary = div()
        .debug_selector(|| "filter-size-summary".into())
        .px(space::SM)
        .py(space::XS)
        .bg(theme.hover_fill())
        .text_size(text::BODY)
        .text_color(theme.foreground)
        .child(if app.size_error.is_some() {
            "Not applied yet: put the size right first".to_owned()
        } else {
            app.filter_sentence()
        });
    let actions = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        // Only when there is something to clear, rather than greyed out.
        .children(chosen.then(|| {
            button("filter-clear", "Clear all", ButtonVariant::Outline, cx)
                .debug_selector(|| "filter-clear".into())
                .min_h(size::TARGET)
                .text_size(text::TITLE)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.clear_chosen_filter(window, cx);
                }))
        }))
        .child(div().flex_1())
        .child(
            div()
                .text_size(text::BODY)
                .text_color(theme.secondary)
                .child("Esc closes"),
        )
        .child(
            // Never disabled: a bad size is answered beside its field,
            // and the keyboard is put there.
            button("filter-apply", "Apply", ButtonVariant::Primary, cx)
                .debug_selector(|| "filter-apply".into())
                .min_h(size::TARGET)
                .text_size(text::TITLE)
                .font_weight(FontWeight::BOLD)
                .child(
                    div()
                        .text_size(text::BODY)
                        .font_weight(FontWeight::NORMAL)
                        .child("Enter"),
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.press_apply(window, cx);
                })),
        );

    // A focus scope, so Tab and Shift+Tab walk the menu's controls.
    let menu = gpui_omarchy::focus_scope("filter-menu")
        .debug_selector(|| "filter-menu".into())
        .occlude()
        .child(
            card_surface(cx)
                .w(size::FILTER_MENU)
                .p(space::MD)
                .gap(space::MD)
                // Solid, where a tooltip is not: the mosaic's labels
                // showing through would sit behind words to be read.
                .bg(theme.background)
                .child(header)
                .child(kinds)
                .child(separator(cx))
                .child(menu_heading(
                    "File size",
                    "Sizes apply to files, not folders",
                    theme,
                ))
                .child(sizes)
                .child(summary)
                .child(actions)
                .children(app.notice.as_ref().map(|(text, status)| {
                    div()
                        .text_size(text::BODY)
                        .text_color(widgets::alert_color(*status, cx))
                        .child(text.clone())
                })),
        );
    // Hung below the button and deferred, so it paints over the mosaic.
    buttons(
        holder.child(
            div().absolute().top_full().left_0().child(
                deferred(
                    anchored()
                        .snap_to_window_with_margin(px(8.))
                        .offset(gpui_kit::point(px(0.), px(4.)))
                        .child(menu),
                )
                .with_priority(2),
            ),
        ),
    )
}

/// What the whole scan found, as one quiet line; unreadable paths are
/// flagged in the warning colour when there are any.
fn scan_totals(app: &Disktree, theme: &Theme) -> Div {
    if app.is_indexing() {
        return div()
            .text_size(text::CAPTION)
            .text_color(theme.secondary)
            .child(if app.is_refreshing() {
                "Refreshing · showing the previous scan"
            } else {
                "Live overview · incomplete · top-level contributions"
            });
    }
    let tree = app.tree();
    let bytes = tree.map_or(app.progress.bytes, |node| node.bytes);
    let files = tree.map_or(app.progress.files, |node| node.files);
    let dirs = tree.map_or(app.progress.dirs, |node| u64::from(node.dirs));
    let errors = app.progress.errors;
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .flex_shrink_0()
        .text_size(text::CAPTION)
        .text_color(theme.secondary)
        .child(div().text_color(theme.foreground).child(human_bytes(bytes)))
        .child(format!(
            "· {} files · {} dirs",
            widgets::human_count(files),
            widgets::human_count(dirs)
        ))
        .when(errors > 0, |this| {
            this.child(div().text_color(theme.warning).child(format!(
                "· {} unreadable",
                widgets::human_count(errors)
            )))
        })
        .when(
            matches!(
                app.freshness,
                Some(disktree_scanner::Freshness::Fresh { .. })
            ),
            |this| this.child("· cached"),
        )
}

/// The key to the colours: the categories, or the age ramp in age mode.
/// Clipped from the trailing end when the row runs out of room.
fn legend(app: &Disktree, theme: &Theme, cx: &App) -> Div {
    let item = |swatch: Div, label: &'static str| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(space::XS)
            .flex_shrink_0()
            .child(swatch)
            .child(
                div()
                    .text_size(text::CAPTION)
                    .text_color(theme.secondary)
                    .child(label),
            )
    };
    let mut lane = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::MD)
        .min_w_0()
        .overflow_hidden();
    if app.color_mode == ColorMode::Age {
        for (bucket, (_, label)) in palette::AGE_BUCKETS.iter().enumerate() {
            lane = lane.child(item(
                widgets::swatch(palette::age_accent(theme, bucket)),
                label,
            ));
        }
    } else {
        for category in Category::LEGEND {
            lane = lane.child(item(
                widgets::swatch(palette::category_accent(theme, category)),
                category.label(),
            ));
        }
    }
    let ground = palette::category_fill(theme, Category::Other, 0);
    let hatch = cx.omarchy().bright.opacity(0.5);
    let show_queued = app.is_refreshing();
    let show_stale = matches!(
        app.freshness,
        Some(disktree_scanner::Freshness::Stale { .. })
    );
    let stale_swatch = div()
        .flex_shrink_0()
        .size(size::SWATCH)
        .bg(palette::mix(ground, theme.inset, 0.28));
    let queued_swatch = div()
        .flex_shrink_0()
        .size(size::SWATCH)
        .bg(palette::mix(ground, theme.inset, 0.42))
        .border_1()
        .border_color(theme.control_border());
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::MD)
        .min_w_0()
        .overflow_hidden()
        .child(item(widgets::hatch_swatch(hatch, ground), "Reclaimable"))
        .when(show_stale, |row| row.child(item(stale_swatch, "Stale")))
        .when(show_queued, |row| row.child(item(queued_swatch, "Queued")))
        .child(lane)
}

// ── side panel ──────────────────────────────────────────────────────────

/// Selection, worth a look, marked, and the disk: everything a decision
/// needs, next to the mosaic rather than under it.
fn side_panel(
    app: &Disktree,
    theme: &Theme,
    cx: &Context<'_, Disktree>,
) -> Div {
    let rule = || div().h(px(1.)).bg(theme.divider());
    // A hairline to look at, a wider strip to grab; double-click resets.
    let handle = div()
        .id("panel-handle")
        .debug_selector(|| "panel-handle".into())
        .absolute()
        .top_0()
        .bottom_0()
        .left(px(-3.))
        .w(px(6.))
        .cursor_col_resize()
        .hover(|style| style.bg(theme.accent.opacity(0.35)))
        .on_drag(PanelDrag, |_, _, _, cx| cx.new(|_| NoGhost))
        .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
            if event.click_count() >= 2 {
                this.panel_rems = PANEL_REMS;
                cx.notify();
            }
        }));
    div()
        .relative()
        .flex()
        .flex_col()
        .gap(space::LG)
        .w(Rems(app.panel_rems))
        .flex_shrink_0()
        .min_h_0()
        .px(space::LG)
        .py(space::LG)
        .border_l_1()
        .border_color(theme.divider())
        .bg(theme.surface)
        .child(handle)
        .child(if app.tree().is_none() && app.is_indexing() {
            indexing_progress(app, theme, cx)
        } else {
            selection_section(app, theme, cx)
        })
        .child(rule())
        // The lists scroll; the selection above and the disk below stay put,
        // so the two numbers that matter never leave the screen.
        .child(
            div()
                .id("panel-lists")
                .flex()
                .flex_col()
                .gap(space::LG)
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(worth_section(app, theme, cx))
                .child(rule())
                .child(marked_section(app, theme, cx)),
        )
        .when(app.tree().is_some() && app.is_indexing(), |panel| {
            panel.child(indexing_progress(app, theme, cx))
        })
        .children(notice_line(app, theme, cx))
        .children(privacy_line(app, theme, cx))
        .children(administrator_line(app, theme, cx))
        .child(disk_section(app, theme, cx))
}

/// What the keys act on: compact, static-height summary with Open, Mark and
/// Refresh icon controls in the top right so the lists below never jump.
fn selection_section(
    app: &Disktree,
    theme: &Theme,
    cx: &Context<'_, Disktree>,
) -> Div {
    let target = app.action_target().unwrap_or_else(|| app.crumbs.clone());
    let node = app.node_at(&target);
    let path = app.path_at(&target);
    let marked = path.as_deref().is_some_and(|path| app.marks.contains(path));
    let covered_by = marks_ancestor(app, path.as_deref());
    let is_current_root = target == app.crumbs;
    let can_open = node.is_some_and(|n| n.is_dir() && !is_current_root);
    let can_mark = node.is_some() && !is_current_root;
    let highlight = palette::highlight(theme);

    let open_crumbs = target.clone();
    let open_btn = with_tooltip(
        button("open", "", ButtonVariant::Outline, cx)
            .accessibility_label("Open directory")
            .debug_selector(|| "selection-open".into())
            .tab_stop(false)
            .px(space::XS)
            .py(space::XS)
            .disabled(!can_open)
            .child(
                gpui_omarchy::icon(gpui_omarchy::IconName::FolderOpen)
                    .size(icon::SM)
                    .text_color(if can_open {
                        theme.foreground
                    } else {
                        theme.secondary
                    }),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.go_to(open_crumbs.clone(), cx);
                window.focus(&this.focus, cx);
            })),
        "Open directory · Enter",
    );

    let ancestor = path.as_deref().and_then(|path| app.marked_ancestor(path));
    let mark_crumbs = target.clone();
    let unmark_mode = marked || covered_by.is_some();
    let mark_tip = match &ancestor {
        Some(ancestor) if !marked => {
            format!("Unmark {} · Space", short_name(ancestor, app.path_style()))
        }
        _ if marked => "Unmark · Space".to_owned(),
        _ => "Mark for removal · Space".to_owned(),
    };
    let mark_glyph = if unmark_mode {
        gpui_omarchy::IconName::Close
    } else {
        gpui_omarchy::IconName::Delete
    };
    let mark_icon_color = if !can_mark {
        theme.secondary
    } else if unmark_mode {
        theme.danger
    } else {
        theme.foreground
    };
    let mark_btn_inner = button(
        "mark",
        "",
        if unmark_mode && can_mark {
            ButtonVariant::Danger
        } else {
            ButtonVariant::Outline
        },
        cx,
    )
    .accessibility_label(mark_tip.clone())
    .debug_selector(|| "selection-mark".into())
    .tab_stop(false)
    .px(space::XS)
    .py(space::XS)
    .disabled(!can_mark)
    .child(
        gpui_omarchy::icon(mark_glyph)
            .size(icon::SM)
            .text_color(mark_icon_color),
    )
    .on_click(cx.listener(move |this, _, window, cx| {
        if let Some(ancestor) = ancestor.as_deref().filter(|_| !marked) {
            this.unmark(ancestor, cx);
        } else {
            this.toggle_mark(&mark_crumbs.clone(), cx);
        }
        window.focus(&this.focus, cx);
    }));
    let mark_btn_inner = if unmark_mode && can_mark {
        mark_btn_inner.border_color(theme.danger)
    } else {
        mark_btn_inner
    };
    let mark_btn = with_tooltip(mark_btn_inner, mark_tip);

    let refresh_btn = with_tooltip(
        button("refresh-scan", "", ButtonVariant::Outline, cx)
            .accessibility_label("Refresh scan")
            .debug_selector(|| "refresh-scan".into())
            .tab_stop(false)
            .px(space::XS)
            .py(space::XS)
            .disabled(app.is_indexing())
            .child(
                gpui_omarchy::icon(gpui_omarchy::IconName::RotateCw)
                    .size(icon::SM)
                    .text_color(theme.foreground),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.refresh_scan(cx);
                window.focus(&this.focus, cx);
            })),
        "Refresh scan · r",
    );

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(space::SM)
        .child(widgets::eyebrow("Selection", cx))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(space::XS)
                .child(refresh_btn)
                .child(open_btn)
                .child(mark_btn),
        );

    let section = div()
        .debug_selector(|| "selection-section".into())
        .flex()
        .flex_col()
        .gap(space::SM)
        .h(size::SELECTION_HEIGHT)
        .flex_shrink_0()
        .overflow_hidden()
        .child(header);

    let Some(node) = node else {
        return section.child(
            div()
                .text_color(theme.secondary)
                .child("Point at a tile or select one with the arrows"),
        );
    };
    let root_value = app.tree().map_or(0, |tree| tree.bytes);

    let identity =
        div()
            .flex()
            .flex_col()
            .gap(space::XXS)
            .min_w_0()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(space::SM)
                    .min_w_0()
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(space::XS)
                            .h(text::HEADING)
                            .bg(palette::category_accent(theme, node.category)),
                    )
                    .child(
                        div()
                            .text_size(text::HEADING)
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.bright)
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(node.name.to_string()),
                    ),
            )
            .child(
                div()
                    .text_size(text::CAPTION)
                    .text_color(theme.secondary)
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(path.as_deref().map_or_else(String::new, |path| {
                        app.display_path(path)
                    })),
            );

    let mut chips = Vec::new();
    match app.tile_freshness(&target) {
        treemap_view::TileFreshness::Fresh => {}
        treemap_view::TileFreshness::Stale => {
            chips.push(widgets::chip("Stale", theme.secondary, cx));
        }
        treemap_view::TileFreshness::Scheduled => {
            chips.push(widgets::chip("Queued", theme.secondary, cx));
        }
        treemap_view::TileFreshness::Updating => {
            chips.push(widgets::chip("Refreshing…", theme.foreground, cx));
        }
    }
    if marked {
        chips.push(widgets::chip("Marked", theme.danger, cx));
    } else if let Some(ancestor) = &covered_by {
        chips.push(widgets::chip(
            format!("Goes with {ancestor}"),
            theme.danger,
            cx,
        ));
    }
    if node.read_error {
        chips.push(widgets::chip("Partly unreadable", theme.warning, cx));
    }

    let (number, unit) = match app.options.metric {
        Metric::Bytes => widgets::split_size(&human_bytes(node.bytes)),
        Metric::Files => (widgets::human_count(node.files), "files".into()),
    };
    let share = node.bytes as f32 / root_value.max(1) as f32;
    let measure = div()
        .flex()
        .flex_col()
        .gap(space::XS)
        .child(
            div()
                .flex()
                .flex_row()
                .items_end()
                .justify_between()
                .gap(space::SM)
                .child(widgets::measure(
                    number,
                    text::FIGURE,
                    unit,
                    text::BODY,
                    cx,
                ))
                .when(!chips.is_empty(), |row| {
                    row.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(space::XS)
                            .overflow_hidden()
                            .children(chips),
                    )
                }),
        )
        .child(widgets::bar(share, highlight, cx));

    let fourth = if app.remote.is_none()
        && node.is_dir()
        && let Some(path) = &path
        && crate::git::is_checkout(path)
    {
        let value = match app.git.get(path) {
            Some(Some(state)) => state.summary(),
            Some(None) => "not readable".to_string(),
            None => "asking\u{2026}".to_string(),
        };
        let clean =
            matches!(app.git.get(path), Some(Some(state)) if state.is_clean());
        widgets::figure(
            "Git",
            value,
            if clean { theme.success } else { theme.bright },
            cx,
        )
    } else {
        let kind = node.reclaim.map_or_else(
            || node.category.label().to_string(),
            |reason| {
                format!("{} \u{00b7} {}", node.category.label(), reason.label())
            },
        );
        widgets::figure("Kind", kind, theme.bright, cx)
    };
    let grid = div()
        .flex()
        .flex_col()
        .gap(space::SM)
        .child(
            div()
                .flex()
                .flex_row()
                .gap(space::SM)
                .child(div().flex_1().min_w_0().child(widgets::figure(
                    "Of scan",
                    widgets::percent(node.bytes, root_value),
                    theme.bright,
                    cx,
                )))
                .child(div().flex_1().min_w_0().child(widgets::figure(
                    "Files",
                    widgets::human_count(node.files),
                    theme.bright,
                    cx,
                ))),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(space::SM)
                .child(div().flex_1().min_w_0().child(widgets::figure(
                    "Last write",
                    widgets::ago(crate::state::now_seconds(), node.modified),
                    theme.bright,
                    cx,
                )))
                .child(div().flex_1().min_w_0().child(fourth)),
        );

    section.child(identity).child(measure).child(grid)
}

/// The biggest things that could plausibly go, with their total.
fn worth_section(
    app: &Disktree,
    theme: &Theme,
    cx: &Context<'_, Disktree>,
) -> Div {
    let total: u64 = app.insights.iter().map(|candidate| candidate.bytes).sum();
    let largest = app.insights.first().map_or(1, |candidate| candidate.bytes);
    let highlight = palette::highlight(theme);
    let mut section = div().flex().flex_col().gap(space::XS).child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .pb(space::XS)
            .child(widgets::eyebrow("Worth a look", cx))
            .when(total > 0, |this| {
                this.child(
                    div()
                        .text_size(text::CAPTION)
                        .text_color(highlight)
                        .child(human_bytes(total)),
                )
            }),
    );
    if app.insights.is_empty() {
        return section.child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(if app.tree().is_some() {
                    "Nothing obviously disposable"
                } else {
                    "Waiting for the scan"
                }),
        );
    }
    let selected = app.action_target();
    for (index, candidate) in app.insights.iter().enumerate() {
        let Some(node) = app.node_at(&candidate.crumbs) else {
            continue;
        };
        let (title, detail) = insight_text(app, candidate);
        let accent = palette::category_accent(theme, node.category);
        let active = selected.as_deref() == Some(candidate.crumbs.as_slice());
        let crumbs = candidate.crumbs.clone();
        section = section.child(
            div()
                .id(ElementId::Name(format!("insight-{index}").into()))
                .flex()
                .flex_row()
                .items_center()
                .gap(space::SM)
                .px(space::SM)
                .py(space::XS)
                .when(active, |this| this.bg(theme.hover_fill()))
                .hover(|style| style.bg(theme.hover_fill()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.reveal(crumbs.clone(), cx);
                    window.focus(&this.focus, cx);
                }))
                .child(div().flex_shrink_0().w(px(2.)).h(space::XL).bg(accent))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(text::BODY)
                                .text_color(theme.bright)
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(text::CAPTION)
                                .text_color(theme.secondary.opacity(0.8))
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(detail),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_end()
                        .gap(space::XS)
                        .flex_shrink_0()
                        .w(size::ROW_BAR)
                        .child(
                            div()
                                .text_size(text::BODY)
                                .text_color(theme.bright)
                                .child(human_bytes(candidate.bytes)),
                        )
                        .child(widgets::bar(
                            candidate.bytes as f32 / largest.max(1) as f32,
                            accent,
                            cx,
                        )),
                ),
        );
    }
    section
}

/// A finding's title, as the last two parts of its path, and why it is on
/// the list.
fn insight_text(app: &Disktree, candidate: &Candidate) -> (String, String) {
    let tree = app.tree();
    let chain = tree
        .map_or_else(Vec::new, |tree| tree.resolve_chain(&candidate.crumbs));
    let names: Vec<&str> =
        chain.iter().skip(1).map(|node| &*node.name).collect();
    let tail = names[names.len().saturating_sub(2)..].join("/");
    match &candidate.finding {
        Finding::Reclaimable(reason) => (tail, reason.label().to_string()),
        Finding::Worktrees { count, oldest_days } => (
            tail,
            format!(
                "{count} worktree{} \u{00b7} oldest {oldest_days} d",
                if *count == 1 { "" } else { "s" }
            ),
        ),
        Finding::StaleExperiments { count } => (
            format!("{tail} > {STALE_DAYS} days"),
            format!(
                "{count} experiment{} untouched",
                if *count == 1 { "" } else { "s" }
            ),
        ),
    }
}

/// What is queued for removal, each with a way off the list.
fn marked_section(
    app: &Disktree,
    theme: &Theme,
    cx: &Context<'_, Disktree>,
) -> Div {
    let plan = app.plan();
    let count = app.marks.len();
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(widgets::eyebrow(
            if count == 0 {
                "Marked".to_string()
            } else {
                format!("Marked · {count}")
            },
            cx,
        ))
        .when(count > 0, |this| {
            this.child(
                div()
                    .text_size(text::CAPTION)
                    .text_color(theme.secondary)
                    .child(human_bytes(plan.bytes())),
            )
        });
    let mut section = div().flex().flex_col().gap(space::XS).child(header);
    if count == 0 {
        return section.child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child("Space marks the tile you point at"),
        );
    }
    for (index, item) in app.marks.items().iter().take(MARKED_ROWS).enumerate()
    {
        let category = app
            .crumbs_for_path(&item.path)
            .and_then(|crumbs| app.node_at(&crumbs))
            .map_or(Category::Other, |node| node.category);
        let path = item.path.clone();
        section = section.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(space::SM)
                .text_size(text::CAPTION)
                .child(
                    div()
                        .flex_shrink_0()
                        .size(space::SM)
                        .rounded_full()
                        .bg(palette::category_accent(theme, category)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme.foreground)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(app.display_path(&item.path)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(theme.secondary)
                        .child(human_bytes(item.bytes)),
                )
                .child(
                    div()
                        .id(ElementId::Name(format!("unmark-{index}").into()))
                        .flex_shrink_0()
                        .px(space::XS)
                        .text_color(theme.secondary.opacity(0.7))
                        .hover(|style| style.text_color(theme.danger))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.unmark(&path, cx);
                            window.focus(&this.focus, cx);
                        }))
                        .child("\u{00d7}"),
                ),
        );
    }
    if count > MARKED_ROWS {
        section = section.child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(format!(
                    "+{} more on the review screen",
                    count - MARKED_ROWS
                )),
        );
    }
    if !plan.covered.is_empty() || !plan.blocked.is_empty() {
        section = section.child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(format!(
                    "{} nested \u{00b7} {} kept back",
                    plan.covered.len(),
                    plan.blocked.len()
                )),
        );
    }
    section
}

/// Marked rows the panel lists before pointing at the review screen.
const MARKED_ROWS: usize = 6;

/// The last thing that happened, or a scan error, above the disk.
fn notice_line(app: &Disktree, theme: &Theme, cx: &App) -> Option<Div> {
    let (message, color) = if let Some(error) = &app.scan_error {
        (error.clone(), theme.danger)
    } else {
        let (message, status) = app.notice.as_ref()?;
        (message.clone(), widgets::alert_color(*status, cx))
    };
    Some(
        div()
            .px(space::SM)
            .py(space::XS)
            .border_1()
            .border_color(color.opacity(0.5))
            .text_color(color)
            .text_size(text::CAPTION)
            .child(message),
    )
}

/// Why folders were unreadable on macOS, and the one place to fix it.
///
/// Only once the scan has hit something it could not read and the process is
/// known to lack Full Disk Access: an unreadable folder has other causes, and
/// the hint must not nag when it would not help. A grant needs a relaunch, and
/// started from a terminal it is the terminal that needs it.
fn privacy_line(
    app: &Disktree,
    theme: &Theme,
    cx: &Context<'_, Disktree>,
) -> Option<Div> {
    if app.progress.errors == 0 || app.full_disk_access != Some(false) {
        return None;
    }
    let color = theme.warning;
    let errors = app.progress.errors;
    let noun = if errors == 1 { "item" } else { "items" };
    Some(
        div()
            .flex()
            .flex_col()
            .gap(space::SM)
            .px(space::SM)
            .py(space::SM)
            .border_1()
            .border_color(color.opacity(0.5))
            .text_size(text::CAPTION)
            .child(div().text_color(color).child(format!(
                "macOS kept {} {noun} unreadable. Give disktree Full Disk \
                 Access, or your terminal if you started it there, then \
                 reopen it.",
                widgets::human_count(errors)
            )))
            .child(
                button(
                    "privacy",
                    "Open Privacy Settings",
                    ButtonVariant::Outline,
                    cx,
                )
                .tab_stop(false)
                .justify_center()
                .on_click(cx.listener(
                    |this, _, window, cx| {
                        cx.open_url(
                            disktree_core::access::FULL_DISK_ACCESS_SETTINGS,
                        );
                        window.focus(&this.focus, cx);
                    },
                )),
            ),
    )
}

/// The faster, fuller scan an administrator gets on Windows, and the way to
/// it. Only where it would help: on a whole NTFS drive walked without `-l`,
/// which is then read from its file table instead, or once the walk was
/// refused something. Hidden once asked, and while a removal runs, which a
/// restart would cut short.
fn administrator_line(
    app: &Disktree,
    theme: &Theme,
    cx: &Context<'_, Disktree>,
) -> Option<Div> {
    if app.remote.is_some()
        || app.administrator != Some(false)
        || app.restarting
        || app.run.is_some()
    {
        return None;
    }
    let errors = app.progress.errors;
    let message = if errors > 0 {
        let noun = if errors == 1 { "item" } else { "items" };
        // With `-l` the elevated copy walks too: only the reading is gained.
        let faster = if app.options.follow_links {
            ""
        } else {
            ", and a whole drive several times faster"
        };
        format!(
            "Windows kept {} {noun} unreadable. Run as administrator to read \
             them{faster}.",
            widgets::human_count(errors)
        )
    } else if app.file_table && !app.options.follow_links {
        "Run as administrator to read the whole drive from its file table: \
         several times faster than this walk."
            .to_owned()
    } else {
        return None;
    };
    // Marks live only in this process; the new one starts without them.
    let message = if app.marks.is_empty() {
        message
    } else {
        format!("{message} Restarting drops the marks.")
    };
    let color = theme.warning;
    Some(
        div()
            .flex()
            .flex_col()
            .gap(space::SM)
            .px(space::SM)
            .py(space::SM)
            .border_1()
            .border_color(color.opacity(0.5))
            .text_size(text::CAPTION)
            .child(div().text_color(color).child(message))
            .child(
                button(
                    "administrator",
                    "Restart as Administrator",
                    ButtonVariant::Outline,
                    cx,
                )
                .tab_stop(false)
                .justify_center()
                .on_click(cx.listener(
                    |this, _, window, cx| {
                        window.focus(&this.focus, cx);
                        this.restart_as_administrator(cx);
                    },
                )),
            ),
    )
}

/// Free space on the volume now, and after the marks go.
fn disk_section(
    app: &Disktree,
    theme: &Theme,
    cx: &Context<'_, Disktree>,
) -> Div {
    let device = app.device.clone().unwrap_or_default();
    // The disk header doubles as the way to another volume: it opens the
    // picker, like `V` does. A plain label would hide that the scan can move.
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .child(widgets::eyebrow("Disk", cx))
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary.opacity(0.6))
                .child(device),
        )
        .child(div().flex_1())
        .child(
            button("volumes", "Switch…", ButtonVariant::Outline, cx)
                .tab_stop(false)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_volumes(cx);
                    this.apply_focus(window, cx);
                })),
        );
    let mut section = div().flex().flex_col().gap(space::SM).child(header);
    let Some(space_info) = app.space else {
        return section.child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child("Free space is not available here"),
        );
    };
    let plan = app.plan();
    // The meter measures this volume, so it projects only the marks whose
    // bytes come back to it; the rest is said, never added.
    let reclaiming = plan.reclaim();
    let after = space_info.after_removing(reclaiming);
    let highlight = palette::highlight(theme);
    let (number, unit) =
        widgets::split_size(&human_bytes(space_info.available));
    let total = space_info.total.max(1) as f32;
    let used_now = (space_info.used() as f32 / total).clamp(0.0, 1.0);
    let used_after = (after.used() as f32 / total).clamp(0.0, used_now);

    section = section.child(
        div()
            .flex()
            .flex_row()
            .items_end()
            .child(widgets::measure(
                number,
                text::FIGURE,
                format!("{unit} free"),
                text::BODY,
                cx,
            ))
            .child(div().flex_1())
            .when(reclaiming > 0, |this| {
                // Lifted like the unit beside the figure, onto its baseline.
                this.child(
                    div()
                        .text_size(text::TITLE)
                        .line_height(text::TITLE)
                        .pb(gpui_kit::Rems(
                            (text::FIGURE.0 - text::TITLE.0) * 0.2,
                        ))
                        .text_color(highlight)
                        .child(format!(
                            "→ {} free",
                            human_bytes(after.available)
                        )),
                )
            }),
    );
    // Used space from the left; the slice the marks give back is the hatched
    // end of it, so the gap it leaves is exactly what comes back.
    section = section.child(
        div()
            .relative()
            .w_full()
            .h(space::SM)
            .bg(theme.foreground.opacity(0.08))
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top_0()
                    .h_full()
                    .w(relative(used_after))
                    .bg(theme.foreground.opacity(0.28)),
            )
            .child(
                div()
                    .absolute()
                    .left(relative(used_after))
                    .top_0()
                    .h_full()
                    .w(relative(used_now - used_after))
                    .bg(highlight.opacity(0.25))
                    .child(
                        div()
                            .size_full()
                            .bg(pattern_slash(highlight, 1.0, 3.0)),
                    ),
            ),
    );
    if let Some(left_out) = not_counted(&plan) {
        section = section.child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(format!("not counted here: {left_out}")),
        );
    }
    section
        .child(
            div()
                .flex()
                .flex_row()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(format!("{} used", human_bytes(space_info.used())))
                .child(div().flex_1())
                .child(format!("{} total", human_bytes(space_info.total))),
        )
        .children(
            (!app.marks.is_empty())
                .then(|| review_button(app, reclaiming, theme, cx)),
        )
}

/// What the volume meter leaves out, and why, when it leaves anything out:
/// bytes marked on another volume come back there, and bytes no volume can
/// be found for are not claimed at all. `None` when every marked byte is
/// this volume's, which is the usual case.
fn not_counted(plan: &Plan) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if plan.foreign() > 0 {
        parts.push(format!("{} on other volumes", human_bytes(plan.foreign())));
    }
    if plan.unattributed() > 0 {
        parts.push(format!(
            "{} could not be placed",
            human_bytes(plan.unattributed())
        ));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// The way to the review screen, where the saving is: it says what is
/// marked and what it frees, so the number that matters is the thing to
/// press. Outlined in the highlight, so it does not compete with the filled
/// "Mark for removal" above it.
fn review_button(
    app: &Disktree,
    reclaiming: u64,
    theme: &Theme,
    cx: &Context<'_, Disktree>,
) -> impl IntoElement {
    let highlight = palette::highlight(theme);
    let count = app.marks.len();
    div()
        .id("review")
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .mt(space::XS)
        .px(space::MD)
        .py(space::SM)
        .border_1()
        .border_color(highlight)
        .bg(highlight.opacity(0.1))
        .hover(move |style| style.bg(highlight.opacity(0.18)))
        .active(move |style| style.bg(highlight.opacity(0.26)))
        .on_click(cx.listener(|this, _, window, cx| {
            this.screen = Screen::Review;
            cx.notify();
            window.focus(&this.focus, cx);
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(text::BODY)
                .text_color(highlight)
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(format!(
                    "Review {count} marked · frees {}…",
                    human_bytes(reclaiming)
                )),
        )
        .child(gpui_omarchy::keycap("c", cx))
}

// ── key bar ─────────────────────────────────────────────────────────────

/// The keys, quietly: outlines and light labels, there when needed. The key
/// to every other key and the scan's own numbers hold the trailing edge.
fn key_bar(app: &Disktree, theme: &Theme, cx: &App) -> Div {
    // Most useful first, so a narrow window clips the least useful.
    let hints: [(&str, &str); 11] = [
        ("space", "mark"),
        ("enter", "open"),
        ("\u{232b}", "up"),
        ("c", "review"),
        ("hjkl", "move"),
        ("/", "filter"),
        ("[ ]", "depth"),
        ("t", "mode"),
        ("0", "reset"),
        ("v", "volumes"),
        ("r", "rescan"),
    ];
    let mut lane = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::LG)
        .flex_1()
        .min_w_0()
        .overflow_hidden();
    for (keys, label) in hints {
        lane = lane.child(widgets::hint(keys, label, cx).flex_shrink_0());
    }

    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::LG)
        .px(space::LG)
        .py(space::XS)
        .border_t_1()
        .border_color(theme.divider())
        .child(lane);
    if (app.view.scale - 1.0).abs() > 0.01 {
        row = row.child(
            div()
                .flex_shrink_0()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(format!("{:.1}\u{00d7}", app.view.scale)),
        );
    }
    let scan = if app.is_indexing() {
        "Indexing · incomplete".to_string()
    } else if app.progress.cancelled {
        format!(
            "scan cancelled \u{00b7} {} entries \u{00b7} r scans again",
            widgets::human_count(app.progress.files)
        )
    } else {
        let elapsed = app.scan_elapsed.map_or_else(String::new, |time| {
            format!(" \u{00b7} {:.1} s", time.as_secs_f32())
        });
        format!(
            "scan {} entries{elapsed}",
            widgets::human_count(app.progress.files)
        )
    };
    row.child(widgets::hint("?", "all keys", cx).flex_shrink_0())
        .child(
            div()
                .flex_shrink_0()
                .text_size(text::CAPTION)
                .text_color(theme.secondary.opacity(0.7))
                .child(scan),
        )
}

/// What the viewport shows while the first scan is running.
fn scanning_panel(
    app: &Disktree,
    theme: &Theme,
    cx: &Context<'_, Disktree>,
) -> Div {
    let error = app.scan_error.as_ref();
    div()
        .debug_selector(move || {
            if error.is_some() {
                "scan-error"
            } else {
                "scan-reading"
            }
            .into()
        })
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .items_start()
        .justify_start()
        .p(space::XL)
        .gap(space::MD)
        .bg(theme.inset)
        .text_size(text::BODY)
        .text_color(theme.secondary)
        .child(if error.is_some() {
            "Scan failed"
        } else if app.progress.cancelled {
            "Indexing stopped"
        } else {
            "Waiting for the first indexed entries…"
        })
        .children(error.map(|error| {
            div()
                .max_w(size::HELP)
                .text_color(theme.danger)
                .child(error.clone())
        }))
        .when(!app.is_indexing(), |panel| {
            panel.child(
                button("scan-again", "Scan again", ButtonVariant::Outline, cx)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start_scan(cx);
                        window.focus(&this.focus, cx);
                    })),
            )
        })
}

/// Narrow windows retain the essential counters in a compact footer.
fn indexing_compact(
    app: &Disktree,
    theme: &Theme,
    cx: &Context<'_, Disktree>,
) -> Div {
    div()
        .debug_selector(|| "indexing-compact".into())
        .flex()
        .items_center()
        .gap(space::MD)
        .min_w_0()
        .text_size(text::BODY)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(theme.mono_font.clone())
                .child(format!(
                    "{} files",
                    widgets::human_count(app.progress.files)
                )),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(theme.mono_font.clone())
                .child(format!("{} measured", human_bytes(app.progress.bytes))),
        )
        .child(
            button("cancel-scan", "Stop", ButtonVariant::Outline, cx).on_click(
                cx.listener(|this, _, window, cx| {
                    this.cancel_scan(cx);
                    window.focus(&this.focus, cx);
                }),
            ),
        )
}

/// Progress has one owner. Stable rows and mono values prevent digit,
// unit and path changes from pushing the rest of the screen around.
/// Dense, unified scan status card used for both initial cold indexing and
/// background cache refreshes. Every row uses fixed heights and equal flex
/// columns so live counters and long paths never shift the sidebar layout.
fn indexing_progress(
    app: &Disktree,
    theme: &Theme,
    cx: &Context<'_, Disktree>,
) -> Div {
    let elapsed = app.scan_started.map_or(0, |at| at.elapsed().as_secs());
    let (heading, why) = app.scan_activity_summary().unwrap_or_else(|| {
        (
            if app.is_refreshing() {
                "Refreshing".into()
            } else {
                "Scanning".into()
            },
            if app.remote.is_some() {
                app.remote_progress.stage.label().to_owned()
            } else {
                "Reading this computer".into()
            },
        )
    });
    let meta_badge = if app.progress.errors > 0 {
        format!(
            "{elapsed} s · {} err",
            widgets::human_count(app.progress.errors)
        )
    } else {
        format!("{elapsed} s")
    };
    let path = if app.remote.is_some() {
        app.remote_progress.directory.as_deref()
    } else {
        app.active_scan_path.as_deref().or_else(|| {
            app.scan_preview
                .as_ref()
                .and_then(|preview| preview.directory.as_deref())
        })
    };
    let full_path = path.map_or_else(
        || "Waiting for first directory…".into(),
        |path| path.display().to_string(),
    );
    // Split by the scanned machine's rules: a Unix host's `a\b` is one name.
    let names = path.map(|path| app.path_style().names(path));
    let names = names.as_deref().unwrap_or_default();
    let short_path = if names.len() > 3 {
        format!("…/{}", names[names.len() - 3..].join("/"))
    } else {
        full_path.clone()
    };

    let stat = |label: &'static str, value: String, id: &'static str| {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .debug_selector(move || id.into())
                    .h(size::PROGRESS_ROW)
                    .truncate()
                    .font_family(theme.mono_font.clone())
                    .text_size(text::BODY)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.bright)
                    .child(value),
            )
            .child(
                div()
                    .h(size::PROGRESS_ROW)
                    .truncate()
                    .text_size(text::CAPTION)
                    .text_color(theme.secondary)
                    .child(label),
            )
    };

    div()
        .debug_selector(|| "indexing-progress".into())
        .flex()
        .flex_col()
        .min_w_0()
        .gap(space::XS)
        .p(space::MD)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.divider())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(space::SM)
                .h(size::PROGRESS_ROW)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(space::XS)
                        .min_w_0()
                        .flex_1()
                        .child(
                            gpui_omarchy::icon(
                                gpui_omarchy::IconName::RotateCw,
                            )
                            .size(icon::SM)
                            .text_color(theme.accent)
                            .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(widgets::eyebrow(heading, cx)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(theme.mono_font.clone())
                                .text_size(text::CAPTION)
                                .text_color(theme.secondary)
                                .child(format!("· {meta_badge}")),
                        ),
                )
                .child(with_tooltip(
                    button("cancel-scan", "Stop", ButtonVariant::Outline, cx)
                        .tab_stop(false)
                        .px(space::XS)
                        .py(space::XXS)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.cancel_scan(cx);
                            window.focus(&this.focus, cx);
                        })),
                    "Stop scan · Esc",
                )),
        )
        .child(
            div()
                .h(size::PROGRESS_ROW)
                .min_w_0()
                .truncate()
                .text_size(text::CAPTION)
                .text_color(theme.foreground)
                .child(why),
        )
        .when_some(app.auth_url.clone(), |panel, url| {
            panel.child(
                button(
                    "indexing-auth-link",
                    "Open login link",
                    ButtonVariant::Outline,
                    cx,
                )
                .on_click(move |_, _, cx| {
                    cx.open_url(&url);
                }),
            )
        })
        .child(
            div()
                .flex()
                .flex_row()
                .gap(space::SM)
                .pt(space::XXS)
                .child(stat(
                    "Measured",
                    human_bytes(app.progress.bytes),
                    "indexing-bytes",
                ))
                .child(stat(
                    "Files",
                    widgets::human_count(app.progress.files),
                    "indexing-files",
                ))
                .child(stat(
                    "Dirs",
                    widgets::human_count(app.progress.dirs),
                    "indexing-dirs",
                )),
        )
        .child(with_tooltip(
            div()
                .id("indexing-directory")
                .debug_selector(|| "scan-directory".into())
                .h(size::PROGRESS_ROW)
                .min_w_0()
                .truncate()
                .font_family(theme.mono_font.clone())
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(short_path),
            full_path,
        ))
}

fn find_field(app: &Disktree, theme: &Theme) -> Div {
    let applied = app.find.is_applied();
    let editing = app.find.is_editing();
    let query = app.find.query();
    // What the text matches, said beside it as it is typed, and what Enter
    // and Escape will do with it.
    let (summary, hint) = match app.find.matches() {
        None if app.find.is_searching() => ("searching…".to_string(), ""),
        None => (String::new(), "type to filter"),
        Some(matches) if matches.count == 0 => {
            ("no matches".to_string(), "esc clears")
        }
        Some(matches) => (
            format!(
                "{} match{} · {}",
                widgets::human_count(matches.count as u64),
                if matches.count == 1 { "" } else { "es" },
                human_bytes(matches.bytes)
            ),
            if applied {
                "esc clears"
            } else {
                "enter shows only these"
            },
        ),
    };
    let highlight = palette::highlight(theme);
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .px(space::SM)
        .py(space::XS)
        .min_w_0()
        .border_1()
        .border_color(if editing {
            theme.accent
        } else if applied {
            highlight
        } else {
            theme.control_border()
        })
        .bg(theme.normal_fill())
        .text_size(text::BODY)
        .child(
            gpui_omarchy::icon(gpui_omarchy::IconName::Search)
                .size(icon::SM)
                .text_color(if applied { highlight } else { theme.secondary }),
        )
        .child(if query.is_empty() {
            div()
                .text_color(theme.secondary.opacity(0.7))
                .child("Filter by name")
        } else {
            div().text_color(theme.bright).child(query.to_owned())
        })
        .when(!summary.is_empty(), |this| {
            this.child(
                div()
                    .text_size(text::CAPTION)
                    .text_color(if applied {
                        highlight
                    } else {
                        theme.secondary
                    })
                    .whitespace_nowrap()
                    .child(summary),
            )
        })
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary.opacity(0.6))
                .whitespace_nowrap()
                .child(hint),
        )
}

fn short_name(path: &std::path::Path, style: PathStyle) -> String {
    style.file_name(path).map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// The marked ancestor of a path, if any, so the UI can explain nesting.
fn marks_ancestor(
    app: &Disktree,
    path: Option<&std::path::Path>,
) -> Option<String> {
    let path = path?;
    app.marks
        .items()
        .iter()
        .filter(|item| app.path_style().is_below(path, &item.path))
        .map(|item| short_name(&item.path, app.path_style()))
        .next()
}

// ── review ──────────────────────────────────────────────────────────────

fn review(
    app: &Disktree,
    window: &mut Window,
    cx: &mut Context<'_, Disktree>,
) -> Div {
    let theme = cx.omarchy().clone();
    let plan = app.plan();
    let items: Vec<Target> = app.marks.items().to_vec();
    let covered: Vec<Target> = plan.covered.clone();
    let blocked = plan.blocked.clone();

    let mut list = div()
        .id("marked-list")
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .overflow_y_scroll()
        .border_1()
        .border_color(theme.border)
        .bg(theme.inset);

    if items.is_empty() {
        list = list.child(
            div()
                .p(space::XXL)
                .text_color(theme.secondary)
                .child("Nothing is marked. Go back and mark what should go."),
        );
    }

    for (index, item) in items.iter().take(LIST_LIMIT).enumerate() {
        let is_covered =
            covered.iter().any(|covered| covered.path == item.path);
        let blocked_reason = blocked
            .iter()
            .find(|blocked| blocked.path == item.path)
            .map(|blocked| blocked.reason.clone());
        list = list.child(mark_row(
            index,
            item,
            is_covered,
            blocked_reason,
            app,
            &theme,
            cx,
        ));
    }
    if items.len() > LIST_LIMIT {
        list = list.child(
            div()
                .px(space::MD)
                .py(space::SM)
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(format!(
                    "{} more are marked and will be removed too. Unmark them in the treemap.",
                    items.len() - LIST_LIMIT
                )),
        );
    }

    let summary = review_summary(app, &plan, &theme, window, cx);
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(screen_header(
            "Review",
            &format!(
                "{} marked \u{00b7} {} to free",
                app.marks.len(),
                human_bytes(plan.bytes())
            ),
            &theme,
            cx,
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .gap(space::LG)
                .p(space::LG)
                .flex_1()
                .min_h_0()
                .child(list)
                .child(summary),
        )
        .child(review_footer(app, &theme, cx))
}

/// One marked path. Lanes are fixed, so names, bars and sizes line up down
/// the list and sizes can be compared by eye.
fn mark_row(
    index: usize,
    item: &Target,
    covered: bool,
    blocked: Option<String>,
    app: &Disktree,
    theme: &Theme,
    cx: &Context<'_, Disktree>,
) -> Div {
    let root_value = app.tree().map_or(0, |tree| tree.bytes);
    let path_text = app.display_path(&item.path);
    let color = if blocked.is_some() || covered {
        theme.secondary
    } else {
        theme.foreground
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::MD)
        .px(space::MD)
        .py(space::SM)
        .border_b_1()
        .border_color(theme.divider())
        .child(
            gpui_omarchy::icon(if item.is_dir {
                gpui_omarchy::IconName::FolderOpen
            } else {
                gpui_omarchy::IconName::File
            })
            .size(icon::SM)
            .flex_shrink_0()
            .text_color(theme.secondary),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(space::XXS)
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .min_w_0()
                        .text_color(color)
                        .child(short_name(&item.path, app.path_style())),
                )
                .child(
                    div()
                        .text_size(text::CAPTION)
                        .text_color(theme.secondary)
                        .child(path_text),
                ),
        )
        .children(covered.then(|| {
            widgets::chip("Inside a marked directory", theme.secondary, cx)
        }))
        .children(
            blocked.map(|reason| widgets::chip(reason, theme.warning, cx)),
        )
        .child(div().w(size::SHARE_LANE).flex_shrink_0().child(
            widgets::glyph_bar(
                item.bytes,
                root_value.max(1),
                8,
                theme.secondary,
                cx,
            ),
        ))
        .child(
            // Comparable numbers right-align.
            div()
                .w(size::SIZE_LANE)
                .flex_shrink_0()
                .flex()
                .justify_end()
                .text_color(theme.bright)
                .child(human_bytes(item.bytes)),
        )
        .child(
            button(
                ElementId::Name(SharedString::from(format!("unmark-{index}"))),
                "Unmark",
                ButtonVariant::Outline,
                cx,
            )
            .on_click(cx.listener({
                let path = item.path.clone();
                move |this, _, _, cx| this.unmark(&path.clone(), cx)
            })),
        )
}

fn review_summary(
    app: &Disktree,
    plan: &disktree_core::removal::Plan,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<'_, Disktree>,
) -> Div {
    // What comes back to the volume on screen, which is all its meter can
    // project; the totals below say what the removal does in full.
    let reclaiming = plan.reclaim();
    // The part of the saving that lands elsewhere, said rather than added to
    // this volume's projection, so the two numbers cannot be confused.
    let left_out = not_counted(plan)
        .map(|left_out| widgets::row("Not counted here", left_out, cx));
    let trash = app.trash_backend.is_available();

    // One silhouette for one either-or choice, reversible option first.
    let entity = cx.entity().downgrade();
    let mode = button_group(
        "removal-mode",
        vec![
            ChoiceItem::new("trash", "Move to trash").disabled(!trash),
            ChoiceItem::new("permanent", "Delete permanently"),
        ],
        Some(usize::from(app.removal_mode == RemovalMode::Permanent)),
        move |index, _, cx| {
            let _ = entity.update(cx, |this, cx| {
                this.removal_mode = if index == 0 {
                    RemovalMode::Trash
                } else {
                    RemovalMode::Permanent
                };
                cx.notify();
            });
        },
        window,
        cx,
    );

    let explanation = if app.remote.is_some() {
        "Read-only SSH session. Export the selection; nothing is \
         deleted here. Free space is sampled at scan time."
            .to_string()
    } else {
        match app.removal_mode {
            RemovalMode::Trash => format!(
                "Recoverable from the trash until it is emptied. Uses {}.",
                app.trash_backend.label()
            ),
            RemovalMode::Permanent => {
                "Deleted at once, like rm -rf. Nothing is recoverable."
                    .to_string()
            }
        }
    };

    let mut panel = div()
        .flex()
        .flex_col()
        .gap(space::XL)
        .w(size::REVIEW_SUMMARY)
        .flex_shrink_0()
        .p(space::LG)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(space::SM)
                .child(widgets::section("What happens", cx))
                .children(app.remote.is_none().then_some(mode))
                .child(
                    div()
                        .text_size(text::CAPTION)
                        .text_color(theme.secondary)
                        .child(explanation),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(space::SM)
                .child(widgets::section("Totals", cx))
                .child(widgets::row(
                    "Marked",
                    format!("{}", app.marks.len()),
                    cx,
                ))
                .child(widgets::row(
                    "Acted on",
                    format!("{}", plan.targets.len()),
                    cx,
                ))
                .child(widgets::row(
                    "Nested, go with a parent",
                    format!("{}", plan.covered.len()),
                    cx,
                ))
                .child(widgets::row(
                    "Kept back",
                    format!("{}", plan.blocked.len()),
                    cx,
                ))
                .child(widgets::row(
                    "Space freed",
                    human_bytes(plan.bytes()),
                    cx,
                ))
                .children(left_out),
        );

    if let Some(volume) = app.space {
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap(space::SM)
                .child(widgets::section("Volume", cx))
                .child(widgets::space_meter(volume, reclaiming, cx)),
        );
    }

    if !plan.blocked.is_empty() {
        let mut blocked = div().flex().flex_col().gap(space::XS);
        for item in plan.blocked.iter().take(6) {
            blocked = blocked.child(
                div()
                    .text_size(text::CAPTION)
                    .text_color(theme.warning)
                    .child(format!(
                        "{}: {}",
                        short_name(&item.path, app.path_style()),
                        item.reason
                    )),
            );
        }
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap(space::XS)
                .child(widgets::section("Kept back", cx))
                .child(blocked),
        );
    }

    panel
        .child(div().flex_1())
        .children(notice_line(app, theme, cx))
        .child(export_controls(plan, cx))
        .children(app.remote.is_none().then(|| commit_controls(app, plan, cx)))
}

/// The list handed on instead of acted on: saved as paths, or copied as a
/// prompt for a coding agent to do the cleanup with care.
fn export_controls(
    plan: &disktree_core::removal::Plan,
    cx: &Context<'_, Disktree>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .justify_end()
        .gap(space::SM)
        .child(
            button(
                "save-list",
                "Save list\u{2026}",
                ButtonVariant::Secondary,
                cx,
            )
            .disabled(plan.is_empty())
            .on_click(cx.listener(|this, _, _, cx| {
                this.save_delete_list(cx);
            })),
        )
        .child(
            button(
                "copy-prompt",
                "Copy as prompt",
                ButtonVariant::Secondary,
                cx,
            )
            .disabled(plan.is_empty())
            .on_click(cx.listener(|this, _, _, cx| {
                this.copy_agent_prompt(cx);
            })),
        )
        .child(
            button(
                "save-script",
                "Save delete script…",
                ButtonVariant::Secondary,
                cx,
            )
            .disabled(plan.is_empty())
            .on_click(cx.listener(|this, _, _, cx| {
                this.save_delete_script(cx);
            })),
        )
        .child(
            button(
                "copy-script",
                "Copy delete script",
                ButtonVariant::Secondary,
                cx,
            )
            .disabled(plan.is_empty())
            .on_click(cx.listener(|this, _, _, cx| {
                this.copy_delete_script(cx);
            })),
        )
}

/// The screen's one commitment. Moving to the trash is the default commit,
/// so it is the primary action; a permanent deletion is destructive, so it is
/// the danger action and asks first, which its ellipsis promises.
fn commit_controls(
    app: &Disktree,
    plan: &disktree_core::removal::Plan,
    cx: &Context<'_, Disktree>,
) -> Div {
    let count = plan.targets.len();
    let noun = if count == 1 { "item" } else { "items" };
    let (label, variant) = match app.removal_mode {
        RemovalMode::Trash => (
            format!("Move {count} {noun} to trash"),
            ButtonVariant::Primary,
        ),
        RemovalMode::Permanent => (
            format!("Delete {count} {noun}\u{2026}"),
            ButtonVariant::Danger,
        ),
    };
    let unavailable = plan.is_empty()
        || (app.removal_mode == RemovalMode::Trash
            && !app.trash_backend.is_available());

    div()
        .flex()
        .flex_row()
        .justify_end()
        .gap(space::SM)
        .child(
            button("back", "Back", ButtonVariant::Secondary, cx).on_click(
                cx.listener(|this, _, window, cx| {
                    this.screen = Screen::Explore;
                    cx.notify();
                    window.focus(&this.focus, cx);
                }),
            ),
        )
        .child(
            button("commit", label, variant, cx)
                .disabled(unavailable)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.commit(cx);
                    this.apply_focus(window, cx);
                })),
        )
}

fn review_footer(app: &Disktree, theme: &Theme, cx: &App) -> Div {
    let commit = match app.removal_mode {
        RemovalMode::Trash => "move to trash",
        RemovalMode::Permanent => "delete\u{2026}",
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::LG)
        .px(space::LG)
        .py(space::SM)
        .border_t_1()
        .border_color(theme.divider())
        .children(
            app.remote
                .is_none()
                .then(|| widgets::hint("enter", commit, cx)),
        )
        .children(
            app.remote
                .is_none()
                .then(|| widgets::hint("m", "trash", cx)),
        )
        .children(
            app.remote
                .is_none()
                .then(|| widgets::hint("p", "permanent", cx)),
        )
        .child(widgets::hint("e", "save script", cx))
        .child(widgets::hint("y", "copy script", cx))
        .child(widgets::hint("!", "unmark all", cx))
        .child(widgets::hint("s", "save list", cx))
        .child(widgets::hint("a", "copy as prompt", cx))
        .child(widgets::hint("esc", "back", cx))
        .child(div().flex_1())
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(format!(
                    "{} available",
                    app.space.map_or_else(
                        || "?".into(),
                        |space| human_bytes(space.available)
                    )
                )),
        )
}

// ── running ─────────────────────────────────────────────────────────────

fn running(app: &Disktree, cx: &gpui_kit::Context<'_, Disktree>) -> Div {
    let theme = cx.omarchy().clone();
    let summary = app.run_summary.clone();
    let done = summary.removed + summary.failed as u64;
    let progress = if summary.total == 0 {
        0.0
    } else {
        done as f32 / summary.total as f32
    };

    let mut log = div()
        .id("run-log")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .border_1()
        .border_color(theme.border)
        .bg(theme.inset);
    for (path, outcome) in app.run_log.iter().rev().take(200) {
        let ok = outcome.is_ok();
        log = log.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(space::SM)
                .px(space::MD)
                .py(space::XS)
                .text_size(text::CAPTION)
                .child(
                    gpui_omarchy::icon(if ok {
                        gpui_omarchy::IconName::Check
                    } else {
                        gpui_omarchy::IconName::X
                    })
                    .size(icon::SM)
                    .text_color(if ok {
                        theme.success
                    } else {
                        theme.danger
                    }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(if ok {
                            theme.foreground
                        } else {
                            theme.danger
                        })
                        .child(short_name(path, app.path_style())),
                )
                .children(outcome.as_ref().err().map(|error| {
                    div()
                        .text_size(text::CAPTION)
                        .text_color(theme.warning)
                        .child(error.clone())
                })),
        );
    }

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(screen_header(
            "Removing",
            &format!("{} of {} done", done, summary.total),
            &theme,
            cx,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(space::MD)
                .p(space::LG)
                .flex_1()
                .min_h_0()
                .child(widgets::meter_row(
                    "progress",
                    format!(
                        "{} removed · {} to free",
                        summary.removed,
                        human_bytes(summary.bytes)
                    ),
                    progress,
                    if app.removal_mode == RemovalMode::Permanent {
                        theme.danger
                    } else {
                        theme.accent
                    },
                    cx,
                ))
                .children(
                    app.space.map(|space| widgets::space_meter(space, 0, cx)),
                )
                .child(log),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(space::LG)
                .px(space::LG)
                .py(space::SM)
                .border_t_1()
                .border_color(theme.divider())
                .child(widgets::hint("esc", "stop after the current item", cx)),
        )
}

// ── done ────────────────────────────────────────────────────────────────

fn done(app: &Disktree, cx: &gpui_kit::Context<'_, Disktree>) -> Div {
    let theme = cx.omarchy().clone();
    let summary = app.run_summary.clone();
    let measured = match (app.space_baseline, app.space) {
        (Some(before), Some(after)) => Some(
            after
                .available
                .cast_signed()
                .saturating_sub(before.available.cast_signed()),
        ),
        _ => None,
    };

    let mut failures = div().flex().flex_col().gap(space::XXS);
    for (path, outcome) in app
        .run_log
        .iter()
        .filter(|(_, outcome)| outcome.is_err())
        .take(40)
    {
        failures = failures.child(
            div()
                .flex()
                .flex_row()
                .gap(space::SM)
                .text_size(text::CAPTION)
                .child(
                    div()
                        .text_color(theme.danger)
                        .child(short_name(path, app.path_style())),
                )
                .child(div().text_color(theme.secondary).child(
                    outcome.as_ref().err().cloned().unwrap_or_default(),
                )),
        );
    }

    let mut body = div()
        .flex()
        .flex_col()
        .gap(space::MD)
        .p(space::LG)
        .flex_1()
        .min_h_0()
        .child(
            div()
                .flex()
                .flex_row()
                .gap(space::XXL)
                .child(widgets::stat_colored(
                    "removed",
                    format!("{} items", summary.removed),
                    theme.success,
                    cx,
                ))
                .child(widgets::stat("bytes claimed", human_bytes(summary.bytes), cx))
                .child(widgets::stat_colored(
                    "failed",
                    format!("{}", summary.failed),
                    if summary.failed > 0 {
                        theme.danger
                    } else {
                        theme.secondary
                    },
                    cx,
                ))
                .children(measured.map(|delta| {
                    widgets::stat_colored(
                        "volume freed",
                        if delta >= 0 {
                            format!("+{}", human_bytes(delta.unsigned_abs()))
                        } else {
                            format!("-{}", human_bytes(delta.unsigned_abs()))
                        },
                        if delta >= 0 { theme.success } else { theme.warning },
                        cx,
                    )
                })),
        )
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child("The treemap is being re-scanned so the numbers on screen match the disk again."),
        );

    if let Some(space) = app.space {
        body = body.child(widgets::space_meter(space, 0, cx));
    }
    if app.is_indexing() {
        body = body.child(widgets::meter_row(
            "re-scanning",
            format!("{} files", widgets::human_count(app.progress.files)),
            0.0,
            theme.accent,
            cx,
        ));
    }
    if summary.failed > 0 {
        body = body
            .child(separator(cx))
            .child(widgets::section("what could not be removed", cx))
            .child(failures);
    }

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(screen_header("Done", "removal finished", &theme, cx))
        .child(body)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(space::LG)
                .px(space::LG)
                .py(space::SM)
                .border_t_1()
                .border_color(theme.divider())
                .child(
                    // An acknowledgement: the result is already on screen.
                    button("continue", "Done", ButtonVariant::Primary, cx)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.screen = Screen::Explore;
                            cx.notify();
                            window.focus(&this.focus, cx);
                        })),
                )
                .child(widgets::hint("enter", "continue", cx)),
        )
}

// ── shared ──────────────────────────────────────────────────────────────

fn screen_header(
    title: &str,
    subtitle: &str,
    theme: &Theme,
    cx: &gpui_kit::App,
) -> Div {
    let _ = cx;
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::MD)
        .px(space::LG)
        .py(space::MD)
        .border_b_1()
        .border_color(theme.divider())
        .child(
            div()
                .text_size(text::TITLE)
                .font_weight(FontWeight::BOLD)
                .text_color(theme.bright)
                .child(title.to_string()),
        )
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(subtitle.to_string()),
        )
}

/// A tooltip that follows the cursor above everything else in the window.
///
/// It is a layer of the root view rather than a child of the treemap, so it is
/// never clipped at the edge of the mosaic, and it tracks the pointer the
/// hover logic already maintains, so it cannot lag behind the tile it
/// describes.
pub fn cursor_tooltip(
    app: &Disktree,
    window: &Window,
    cx: &gpui_kit::App,
) -> Option<Div> {
    // Placement is in pixels because the pointer is; the card's own size and
    // gaps come from the rem scale so they follow interface zoom.
    const HEIGHT_REMS: f32 = 6.5;
    let rem = window.rem_size().as_f32();
    let width = size::TOOLTIP.0 * rem;
    let height = HEIGHT_REMS * rem;
    let gap = space::MD.0 * rem;
    let edge = space::XS.0 * rem;

    let pointer = app.pointer?;
    let content = hover_tooltip(app, cx)?;
    let origin = app.treemap_origin.get();
    let window_size = window.bounds().size;

    // Flip to the other side of the pointer rather than overflow the window.
    let anchor_x = origin.x.as_f32() + pointer.x.as_f32();
    let anchor_y = origin.y.as_f32() + pointer.y.as_f32();
    let x = if anchor_x + gap + width > window_size.width.as_f32() {
        (anchor_x - gap - width).max(edge)
    } else {
        anchor_x + gap
    };
    let y = if anchor_y + gap + height > window_size.height.as_f32() {
        (anchor_y - gap - height).max(edge)
    } else {
        anchor_y + gap
    };

    Some(
        card_surface(cx)
            .absolute()
            .left(px(x))
            .top(px(y))
            .child(content),
    )
}

/// The same surface treatment as Omarchy's tooltip, square and bordered,
/// so an anchored surface of this app does not drift from the system's.
/// Translucent so the mosaic stays visible underneath it.
fn card_surface(cx: &gpui_kit::App) -> Div {
    let theme = cx.omarchy();
    div()
        .w(size::TOOLTIP)
        .flex()
        .flex_col()
        .gap(space::XS)
        .px(space::SM)
        .py(space::SM)
        .border_1()
        .border_color(theme.control_border())
        .bg(theme.background.opacity(0.93))
        .text_color(theme.foreground)
        .font_family(appearance::font(theme))
        .text_size(text::CAPTION)
}

/// The card under `<` or `>` while it is hovered: what hovering a tile
/// shows, for the directory the button goes to, so where it leads is known
/// before going. Drawn by the app rather than as a tooltip, which GPUI puts
/// at the pointer, over the button itself.
fn history_card(app: &Disktree, back: bool, cx: &gpui_kit::App) -> Div {
    let (label, keys) = if back {
        ("Back", "alt \u{2190} \u{00b7} side button")
    } else {
        ("Forward", "alt \u{2192} \u{00b7} side button")
    };
    let card = app
        .history_target(back)
        .and_then(|(_, crumbs)| node_card(app, &crumbs, keys, cx));
    card_surface(cx)
        .debug_selector(|| "history-tip".into())
        .map(|surface| match card {
            Some(card) => surface.child(card),
            // Nowhere to go: the button is disabled; say what it is for.
            None => surface.child(format!("{label} \u{00b7} {keys}")),
        })
}

/// The tooltip content for the hovered tile: everything the tile cannot show.
pub fn hover_tooltip(app: &Disktree, cx: &gpui_kit::App) -> Option<Div> {
    let crumbs = app.hovered.as_deref()?;
    let is_dir = app.node_at(crumbs)?.is_dir();
    let keys = if is_dir {
        "space mark · enter open"
    } else {
        "space mark"
    };
    node_card(app, crumbs, keys, cx)
}

/// What is known about the node at `crumbs`, as a card: name, path, size and
/// share, counts, and badges, with `keys` for what can be done from there.
fn node_card(
    app: &Disktree,
    crumbs: &[usize],
    keys: &str,
    cx: &gpui_kit::App,
) -> Option<Div> {
    let theme = cx.omarchy();
    let node = app.node_at(crumbs)?;
    let path = app.path_at(crumbs);
    let parent = crumbs[..crumbs.len().saturating_sub(1)].to_vec();
    let parent_value = app.node_at(&parent).map_or(0, |node| node.bytes);
    let marked = path.as_deref().is_some_and(|path| app.marks.contains(path));
    let hidden = node.name.starts_with('.');
    let covered = marks_ancestor(app, path.as_deref());

    let mut tip =
        div()
            .flex()
            .flex_col()
            .gap(space::XS)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(space::XS)
                    .child(
                        gpui_omarchy::icon(if node.is_dir() {
                            gpui_omarchy::IconName::FolderOpen
                        } else {
                            gpui_omarchy::IconName::File
                        })
                        .size(icon::SM)
                        .text_color(theme.secondary),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.bright)
                            .child(node.name.to_string()),
                    ),
            )
            .child(
                div()
                    .text_size(text::CAPTION)
                    .text_color(theme.secondary)
                    .child(path.as_deref().map_or_else(String::new, |path| {
                        app.display_path(path)
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(space::SM)
                    .child(
                        div()
                            .text_size(text::TITLE)
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.bright)
                            .child(human_bytes(node.bytes)),
                    )
                    .child(widgets::glyph_bar(
                        node.bytes,
                        parent_value.max(1),
                        10,
                        theme.secondary,
                        cx,
                    ))
                    .child(
                        div()
                            .text_size(text::CAPTION)
                            .text_color(theme.secondary)
                            .child(widgets::percent(node.bytes, parent_value)),
                    ),
            )
            .child(
                div()
                    .text_size(text::CAPTION)
                    .text_color(theme.secondary)
                    .child(format!(
                        "{} files · {} dirs · {} direct",
                        widgets::human_count(node.files),
                        widgets::human_count(
                            u64::from(node.dirs)
                                .saturating_sub(u64::from(node.is_dir()))
                        ),
                        human_bytes(node.own_bytes())
                    )),
            );

    let mut badges = div().flex().flex_row().gap(space::XS).flex_wrap();
    match app.tile_freshness(crumbs) {
        treemap_view::TileFreshness::Fresh => {}
        treemap_view::TileFreshness::Stale => {
            badges = badges.child(widgets::chip("Stale", theme.secondary, cx));
        }
        treemap_view::TileFreshness::Scheduled => {
            badges = badges.child(widgets::chip(
                "Queued for refresh",
                theme.secondary,
                cx,
            ));
        }
        treemap_view::TileFreshness::Updating => {
            badges = badges.child(widgets::chip(
                "Refreshing…",
                theme.foreground,
                cx,
            ));
        }
    }
    if hidden {
        badges = badges.child(widgets::chip("Hidden", theme.secondary, cx));
    }
    if marked {
        badges =
            badges.child(widgets::chip("Marked for removal", theme.danger, cx));
    }
    if let Some(ancestor) = covered {
        badges = badges.child(widgets::chip(
            format!("Inside marked {ancestor}"),
            theme.secondary,
            cx,
        ));
    }
    tip = tip.child(badges);
    tip = tip.child(
        div()
            .text_size(text::CAPTION)
            .text_color(theme.secondary.opacity(0.7))
            .child(keys.to_string()),
    );
    Some(tip)
}

/// The modifier the help names for clicks and interface zoom. Both are
/// accepted everywhere; this is the one each platform's users reach for, and
/// on macOS ctrl-click is a right-click.
const MODIFIER_CLICK: &str = if cfg!(target_os = "macos") {
    "\u{2318}-click"
} else {
    "ctrl-click"
};
const MODIFIER_ZOOM: &str = if cfg!(target_os = "macos") {
    "\u{2318} = / - / 0"
} else {
    "ctrl = / - / 0"
};
const MODIFIER_OPEN: &str = if cfg!(target_os = "macos") {
    "\u{2318}O"
} else {
    "ctrl-o"
};

fn help_overlay(app: &Disktree, cx: &Context<'_, Disktree>) -> Stateful<Div> {
    let theme = cx.omarchy().clone();
    let close: fn(&mut Disktree, &mut Context<'_, Disktree>) = |this, cx| {
        this.show_help = false;
        cx.notify();
    };
    // Sentence case, and the tile a key acts on is always the one under the
    // pointer if the pointer moved last, else the keyboard selection.
    let rows = [
        ("space / x", "Mark or unmark the tile you point at"),
        (MODIFIER_CLICK, "Mark without moving the selection"),
        ("enter", "Open that directory, at any depth"),
        ("\u{232b} / esc", "Go up one directory"),
        (
            "alt \u{2190} / \u{2192}",
            "Back or forward, as do the mouse's side buttons",
        ),
        (
            "\u{2190} \u{2191} \u{2193} \u{2192}",
            "Move between tiles at this level",
        ),
        ("tab", "Next largest sibling"),
        ("scroll", "Zoom toward a directory, then go into it"),
        ("shift-scroll", "Pan the magnified view"),
        ("[ / ]", "Draw fewer or more levels at once"),
        ("- / = / 0", "Magnify, shrink, or reset the view"),
        (MODIFIER_ZOOM, "Interface zoom"),
        (
            "/",
            "Filter by name: only matches keep their colour; enter shows only them",
        ),
        ("c", "Review the marked list"),
        ("t", "Size, files or age: what areas and colours say"),
        ("r", "Scan again from the same root"),
        ("esc", "Stop a scan in progress"),
        ("v", "Scan another volume"),
        (MODIFIER_OPEN, "Choose another directory to scan"),
        ("g", "The whole disk; click any directory above to widen"),
        ("d", "Disk usage or apparent size"),
        ("i", "Include or skip hidden entries"),
        ("p", "Show or hide the selection line"),
        (
            "o",
            if cfg!(target_os = "macos") {
                "Show it in Finder"
            } else if cfg!(windows) {
                "Show it in File Explorer"
            } else {
                "Show it in the file manager"
            },
        ),
        ("q", "Quit"),
        ("", ""),
        (
            "Review screen",
            "m trash \u{00b7} p permanent \u{00b7} ! unmark all \u{00b7} s save list \u{00b7} a copy as prompt",
        ),
        ("", "enter commits \u{00b7} esc goes back"),
        ("", "A permanent deletion always asks first"),
    ];

    let mut keys = div().flex().flex_col().gap(space::SM);
    for (key, label) in rows {
        if key.is_empty() && label.is_empty() {
            continue;
        }
        keys = keys.child(
            div()
                .flex()
                .flex_row()
                .gap(space::MD)
                .items_center()
                .child(
                    div()
                        .w(size::KEY_LANE)
                        .flex_shrink_0()
                        .text_size(text::CAPTION)
                        .text_color(theme.accent)
                        .child(key.to_string()),
                )
                .child(
                    div()
                        .text_size(text::BODY)
                        .text_color(theme.foreground)
                        .child(label.to_string()),
                ),
        );
    }

    let card = div()
        .flex()
        .flex_col()
        .gap(space::MD)
        .w(size::HELP)
        .p(space::XL)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .child(page_header(
            "help-close",
            gpui_omarchy::IconName::Keyboard,
            "Keyboard and mouse",
            close,
            cx,
        ))
        .child(keys)
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(format!(
                    "?, esc or a click outside closes \u{00b7} {} \u{00b7} {}",
                    app.root_path.display(),
                    app.options.metric.label()
                )),
        );
    modal("help", &theme, card, close, cx)
}
