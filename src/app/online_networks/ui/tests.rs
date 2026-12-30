use super::super::{Access, Invite, OnlineClient, OwnerFile, ShareLink, SharedData};
use super::clipboard::ClipboardRead;
use super::invitation_forms::{guide_form, invitation_form, manage_invites_form};
use super::owner_forms::{owner_connect_form, publisher_form, reconnect_form};
use super::publish_preview::{
    MAX_ATTRIBUTE_FIELDS, PreviewState, PublishPreview, filter_publish_attributes,
};
use super::widgets::DialogFooter;
use super::{Action, CLIPBOARD_UNAVAILABLE, Dialog, Screen};
use crate::app::test_frame::RunTestFrame;
use crate::graph::routing::MeshNetwork;
use egui::Context;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use zeroize::Zeroizing;

fn painted_text_position(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
    output
        .shapes
        .iter()
        .find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == label => {
                let position = text.pos + egui::vec2(4.0, 4.0);
                shape.clip_rect.contains(position).then_some(position)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("Could not find {label}"))
}

fn click_at(pos: egui::Pos2) -> Vec<egui::Event> {
    let button = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    vec![egui::Event::PointerMoved(pos), button(true), button(false)]
}

#[test]
fn owner_file_connects_only_after_clicking_connect_at_the_shown_origin() {
    let ctx = Context::default();
    let file = OwnerFile::new("https://mesh.example.org:8443", "Hilltop").unwrap();
    let render = |events| {
        let mut connect = false;
        let output = ctx.run_test_frame(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                connect = owner_connect_form(ui, &file, false, true);
            },
        );
        (output, connect)
    };
    let (initial, connect) = render(Vec::new());
    assert!(!connect);
    painted_text_position(&initial, "https://mesh.example.org:8443");
    painted_text_position(&initial, "Administrator");
    let (_, connect) = render(click_at(painted_text_position(&initial, "Connect")));
    assert!(connect);
}

#[test]
fn unnamed_invitation_can_be_created() {
    let ctx = Context::default();
    let mut dialog = Dialog::new(Screen::Share);
    dialog.label = "   ".into();
    let mut render = |events| {
        let mut action = None;
        let output = ctx.run_test_frame(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                action = manage_invites_form(ui, &mut dialog, Some(&[]), false, true, None);
            },
        );
        (output, action)
    };
    let (initial, action) = render(Vec::new());
    assert!(action.is_none());
    let (_, action) = render(click_at(painted_text_position(
        &initial,
        "Create Invitation",
    )));
    assert!(matches!(action, Some(Action::CreateInvite)));
}

#[test]
fn an_unavailable_invitation_list_can_be_retried() {
    let ctx = Context::default();
    let mut dialog = Dialog::new(Screen::Share);
    let mut render = |events, invites: Option<&[Invite]>| {
        let mut action = None;
        let output = ctx.run_test_frame(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                action = manage_invites_form(ui, &mut dialog, invites, false, true, None);
            },
        );
        (output, action)
    };
    let (unavailable, _) = render(Vec::new(), None);
    painted_text_position(&unavailable, "The invitation list is unavailable.");
    let (_, action) = render(
        click_at(painted_text_position(&unavailable, "Refresh Invitations")),
        None,
    );
    assert!(matches!(action, Some(Action::RefreshInvites)));
    let (empty, _) = render(Vec::new(), Some(&[]));
    painted_text_position(&empty, "No active invitations.");
}

#[test]
fn revoking_an_invitation_requires_confirming_the_selected_row() {
    let ctx = Context::default();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(510.0, 640.0));
    let mut dialog = Dialog::new(Screen::Share);
    let invite = crate::app::online_api::Invite {
        id: "10000000-0000-4000-8000-000000000001".into(),
        label: "Survey crew".into(),
        access: Access::Edit,
        expires_at: u64::MAX,
    };
    let mut render = |events| {
        let mut action = None;
        let output = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                action = manage_invites_form(
                    ui,
                    &mut dialog,
                    Some(std::slice::from_ref(&invite)),
                    false,
                    true,
                    None,
                );
            },
        );
        (output, action)
    };
    let (initial, _) = render(Vec::new());
    let revoke = painted_text_position(&initial, "Revoke");
    render(vec![egui::Event::PointerMoved(revoke)]);
    let (_, action) = render(click_at(revoke));
    assert!(action.is_none());
    let (confirm, action) = render(Vec::new());
    assert!(action.is_none());
    let confirm = painted_text_position(&confirm, "Confirm Revoke");
    render(vec![egui::Event::PointerMoved(confirm)]);
    let (_, action) = render(click_at(confirm));
    assert!(matches!(action, Some(Action::Revoke(id)) if id == invite.id));
}

#[test]
fn only_revoking_the_latest_invitation_clears_its_copy_button() {
    let ctx = Context::default();
    let mut dialog = Dialog::new(Screen::Share);
    let link = ShareLink::parse(&format!(
        "https://mesh.example.org/v1/networks/00000000-0000-4000-8000-000000000001#{}",
        "ab".repeat(32)
    ))
    .unwrap();
    dialog.set_invitation("latest".into(), link);
    let has_copy_button = |dialog: &mut Dialog| {
        let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            manage_invites_form(ui, dialog, Some(&[]), false, true, None);
        });
        output.shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "Copy New Link")
        })
    };
    dialog.clear_invitation("previous");
    assert!(has_copy_button(&mut dialog));
    dialog.clear_invitation("latest");
    assert!(!has_copy_button(&mut dialog));
}

#[test]
fn an_uncopied_link_leaves_copy_as_the_primary_invitation_action() {
    let ctx = Context::default();
    let mut dialog = Dialog::new(Screen::Share);
    let link = ShareLink::parse(&format!(
        "https://mesh.example.org/v1/networks/00000000-0000-4000-8000-000000000001#{}",
        "ab".repeat(32)
    ))
    .unwrap();
    dialog.set_invitation("latest".into(), link);
    assert!(dialog.has_uncopied_link());
    let mut render = |events| {
        let mut action = None;
        let output = ctx.run_test_frame(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| action = manage_invites_form(ui, &mut dialog, Some(&[]), false, true, None),
        );
        (output, action)
    };
    let (output, _) = render(Vec::new());
    assert!(!output.shapes.iter().any(|shape| {
        matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "Create Invitation")
    }));
    let (output, _) = render(click_at(painted_text_position(&output, "Copy New Link")));
    assert!(output.platform_output.commands.iter().any(|command| {
        matches!(command, egui::OutputCommand::CopyText(text) if text.ends_with(&"ab".repeat(32)))
    }));
    assert!(!dialog.has_uncopied_link());
}

#[test]
fn narrow_invitation_modal_keeps_status_and_safe_close_actions_visible() {
    let ctx = Context::default();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(310.0, 260.0));
    let render = |events| {
        let mut action = None;
        let output = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |root| {
                egui::Modal::new(egui::Id::new("invitation_footer_test")).show(root.ctx(), |ui| {
                    ui.set_width(278.0);
                    crate::app::ui::window_layout::scrolling_body_with_footer(
                        ui,
                        |ui| {
                            for index in 0..50 {
                                ui.label(format!("Field team {index}"));
                            }
                        },
                        |ui| {
                            action = DialogFooter {
                                progress: None,
                                status: Some("Invitation created."),
                                close: Some(("Close", true)),
                                confirm_close: true,
                            }
                            .show(ui);
                        },
                    );
                });
            },
        );
        (output, action)
    };
    for _ in 0..7 {
        render(Vec::new());
    }
    let (output, _) = render(Vec::new());
    let status = painted_text_position(&output, "Invitation created.");
    let help = painted_text_position(&output, "Online Network Help");
    let keep = painted_text_position(&output, "Keep Dialog Open");
    let close = painted_text_position(&output, "Close Without Copying");
    assert!(
        [status, help, keep, close]
            .into_iter()
            .all(|pos| screen.contains(pos))
    );
    assert!(status.y < keep.y);
    assert!(keep.y < close.y || (keep.y == close.y && keep.x < close.x));
    let (_, action) = render(click_at(keep));
    assert!(matches!(action, Some(Action::KeepDialogOpen)));
    let (output, _) = render(Vec::new());
    let close = painted_text_position(&output, "Close Without Copying");
    render(vec![egui::Event::PointerMoved(close)]);
    let (_, action) = render(click_at(close));
    assert!(matches!(action, Some(Action::CloseWithoutCopying)));
}

#[test]
fn preview_counts_existing_fields_and_only_selected_fields_are_shared() {
    use crate::graph::models::NodeProfile;

    let mut mesh = MeshNetwork::new();
    for (id, fields) in [
        (1, [("Site code", "0012"), ("Contact", "A")]),
        (2, [("Site code", "0049"), ("contact", "B")]),
    ] {
        mesh.add_node(NodeProfile {
            id,
            attributes: fields
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
            ..Default::default()
        });
    }
    let preview = PublishPreview::collect(&mesh);
    assert_eq!(
        preview.fields,
        vec![
            ("Contact".into(), 1),
            ("Site code".into(), 2),
            ("contact".into(), 1)
        ]
    );
    let mut data = SharedData::capture(&mesh.to_state()).unwrap();
    filter_publish_attributes(&mut data, &BTreeSet::from(["Site code".to_owned()]));
    assert_eq!(
        data.nodes[0].attributes,
        BTreeMap::from([("Site code".to_owned(), "0012".to_owned())])
    );
    assert_eq!(mesh.get_node(1).unwrap().attributes.len(), 2);
}

#[test]
fn preview_caps_field_names_but_keeps_the_full_count_of_listed_fields() {
    use crate::graph::models::NodeProfile;

    let mut mesh = MeshNetwork::new();
    mesh.add_node(NodeProfile {
        id: 1,
        attributes: (0..=MAX_ATTRIBUTE_FIELDS)
            .map(|index| (format!("field {index:03}"), String::new()))
            .collect(),
        ..Default::default()
    });
    mesh.add_node(NodeProfile {
        id: 2,
        attributes: BTreeMap::from([("field 000".into(), "other".into())]),
        ..Default::default()
    });
    let preview = PublishPreview::collect(&mesh);
    assert_eq!(preview.fields.len(), MAX_ATTRIBUTE_FIELDS);
    assert_eq!(preview.fields[0], ("field 000".into(), 2));
    assert!(preview.fields_omitted);
}

#[test]
fn publish_form_shows_remembered_publisher_and_field_counts() {
    let ctx = Context::default();
    let secret = "ab".repeat(32);
    let publisher = OnlineClient::for_publisher("https://mesh.example.org", &secret).unwrap();
    let mut dialog = Dialog::new(Screen::Publish);
    dialog.host = "https://mesh.example.org/".into();
    dialog.title = "Mesh sites".into();
    dialog.preview = Some((
        (0, 0),
        PreviewState::Ready(PublishPreview {
            fields: vec![("Site code".into(), 2)],
            ..Default::default()
        }),
    ));
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
        assert!(publisher_form(ui, &mut dialog, Some(&publisher), false, true).is_none());
    });
    let text: Vec<_> = output
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some(text.galley.text()),
            _ => None,
        })
        .collect();
    assert!(text.contains(&"Connected as publisher"));
    assert!(text.contains(&"https://mesh.example.org"));
    assert!(text.iter().any(|text| text.contains("Site code · 2 sites")));
    assert!(!text.iter().any(|text| text.contains(&secret)));
}

#[test]
fn publisher_form_allows_connecting_with_a_saved_token() {
    let ctx = Context::default();
    let mut dialog = Dialog::new(Screen::Connect);
    dialog.host = "https://mesh.example.org".into();
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
        publisher_form(ui, &mut dialog, None, false, true);
    });
    let rendered_text = output.shapes.iter().filter_map(|shape| match &shape.shape {
        egui::Shape::Text(text) => Some(text.galley.text()),
        _ => None,
    });
    let text: Vec<_> = rendered_text.collect();
    assert!(
        text.iter()
            .any(|line| line.contains("Leave blank to use a saved token"))
    );
    assert!(
        !text
            .iter()
            .any(|line| line.contains("Enter the host's 64-character"))
    );
}

#[test]
fn credential_draft_survives_validation_until_network_submission() {
    let mut dialog = Dialog::new(Screen::Publish);
    dialog.secret = Zeroizing::new("a".repeat(64));
    let sent = Arc::new(AtomicBool::new(false));
    dialog.submitting_secret = Some(sent.clone());
    dialog.discard_sent_secret(false);
    assert_eq!(dialog.secret.len(), 64);
    dialog.submitting_secret = Some(sent.clone());
    sent.store(true, Ordering::Release);
    dialog.discard_sent_secret(true);
    assert!(dialog.secret.is_empty());
}

#[test]
fn invitation_form_exposes_host_and_discards_plaintext_undo_history() {
    let ctx = Context::default();
    let token = "a1".repeat(32);
    let mut dialog = Dialog::new(Screen::Paste);
    dialog.secret = Zeroizing::new(format!(
        "https://mesh.example.org/v1/networks/00000000-0000-4000-8000-000000000001#{token}"
    ));
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
        assert!(invitation_form(ui, &mut dialog, false, true).is_none());
    });
    let text: Vec<_> = output
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some(text.galley.text()),
            _ => None,
        })
        .collect();
    assert!(
        text.iter()
            .any(|text| text.contains("https://mesh.example.org"))
    );
    assert!(
        text.iter()
            .any(|text| text.contains("Paste Invitation from Clipboard"))
    );
    assert!(text.iter().any(|text| text.contains("Open Network")));
    assert!(!text.iter().any(|text| text.contains(&token)));
    let state =
        egui::TextEdit::load_state(&ctx, egui::Id::new("ridgecast_online_guest_invitation"))
            .expect("invitation widget state");
    let empty = egui::text::CCursorRange::one(egui::text::CCursor::new(0));
    assert!(!state.undoer().has_undo(&(empty, String::new())));
}

fn deliver_clipboard(dialog: &mut Dialog, value: Option<&str>, revision: u64) {
    let (sender, receiver) = mpsc::channel();
    sender
        .send(
            value
                .map(|value| Zeroizing::new(value.to_owned()))
                .ok_or_else(|| CLIPBOARD_UNAVAILABLE.to_owned()),
        )
        .unwrap();
    dialog.clipboard.pending = Some(ClipboardRead { revision, receiver });
}

#[test]
fn clipboard_text_requires_the_same_valid_invitation_and_explicit_open() {
    let token = "a1".repeat(32);
    let invitation = format!(
        "https://mesh.example.org:8443/v1/networks/00000000-0000-4000-8000-000000000001#{token}"
    );
    for (clipboard, valid) in [
        (None, false),
        (Some("ordinary text"), false),
        (
            Some("https://mesh.example.org/v1/networks/incomplete#bad"),
            false,
        ),
        (Some(invitation.as_str()), true),
    ] {
        let ctx = Context::default();
        let mut dialog = Dialog::new(Screen::Paste);
        deliver_clipboard(&mut dialog, clipboard, 0);
        let mut render = |events| {
            let mut open = None;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    open = invitation_form(ui, &mut dialog, false, true);
                },
            );
            (output, open)
        };
        let (initial, open) = render(Vec::new());
        assert!(open.is_none());
        if valid {
            painted_text_position(&initial, "https://mesh.example.org:8443");
        } else if clipboard.is_some() {
            painted_text_position(
                &initial,
                "Paste a complete RidgeCast invitation link, including its access token.",
            );
        } else {
            painted_text_position(
                &initial,
                "No text could be read from the clipboard. Paste the invitation into the field directly.",
            );
        }
        let (_, opened) = render(click_at(painted_text_position(&initial, "Open Network")));
        assert_eq!(opened.is_some(), valid);
    }
}

#[test]
fn clipboard_reply_preserves_newer_keyboard_input() {
    let mut dialog = Dialog::new(Screen::Paste);
    deliver_clipboard(&mut dialog, Some("previous clipboard text"), 0);
    dialog.clipboard.revision = 1;
    dialog.secret = Zeroizing::new("newer keyboard input".to_owned());
    dialog.clipboard.poll(&mut dialog.secret);
    assert_eq!(dialog.secret.as_str(), "newer keyboard input");
    assert!(dialog.clipboard.pending.is_none());
}

#[test]
fn publisher_reconnect_requires_a_click_and_pins_the_visible_host() {
    let ctx = Context::default();
    let mut dialog = Dialog::new(Screen::ReconnectPublisher);
    let mut render = |events, permitted| {
        let mut result = None;
        let output = ctx.run_test_frame(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                result = reconnect_form(
                    ui,
                    &mut dialog,
                    "Hilltop",
                    "https://mesh.example.org:8443",
                    false,
                    permitted,
                );
            },
        );
        (output, result)
    };
    let (initial, action) = render(Vec::new(), false);
    assert!(action.is_none());
    painted_text_position(&initial, "Hilltop");
    painted_text_position(&initial, "https://mesh.example.org:8443");
    painted_text_position(&initial, "Publisher");
    let click = click_at(painted_text_position(&initial, "Reconnect"));
    assert!(render(click.clone(), false).1.is_none());
    assert!(render(Vec::new(), true).1.is_none());
    assert!(matches!(
        render(click, true).1,
        Some(Action::ReconnectPublisher)
    ));
}

#[test]
fn offline_invitation_button_explains_how_to_enable_it_in_both_levels() {
    use crate::app::InterfaceLevel;
    use crate::app::ui::interface_level;
    for level in [InterfaceLevel::Basic, InterfaceLevel::Advanced] {
        let ctx = Context::default();
        let mut dialog = Dialog::new(Screen::Paste);
        dialog.secret = Zeroizing::new(format!(
            "https://mesh.example.org/v1/networks/00000000-0000-4000-8000-000000000001#{}",
            "a1".repeat(32)
        ));
        let mut frame = |time, events| {
            ctx.run_test_frame(
                egui::RawInput {
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    interface_level::with_level(level, || {
                        assert!(invitation_form(ui, &mut dialog, false, false).is_none());
                    });
                },
            )
        };
        let first = frame(0.0, Vec::new());
        let button = painted_text_position(&first, "Open Network");
        frame(0.5, vec![egui::Event::PointerMoved(button)]);
        // The first tooltip pass measures the popup before painting it.
        frame(1.5, Vec::new());
        let hovered = frame(2.0, Vec::new());
        painted_text_position(
            &hovered,
            "Choose Turn Off Work Offline to contact the host.",
        );
    }
}

#[test]
fn guide_routes_all_four_choices_at_narrow_width_in_both_levels() {
    use crate::app::InterfaceLevel;
    use crate::app::ui::interface_level;
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(265.0, 250.0));
    for level in [InterfaceLevel::Basic, InterfaceLevel::Advanced] {
        for (label, target) in [
            ("Join a network", Screen::Paste),
            ("Open a file", Screen::Guide),
            ("Start a shared network", Screen::CreateOwner),
            ("Share the project I have open", Screen::Publish),
        ] {
            let ctx = Context::default();
            let mut dialog = Dialog::new(Screen::Guide);
            let mut render = |events| {
                let mut action = None;
                let output = ctx.run_test_frame(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        interface_level::with_level(level, || {
                            action = guide_form(ui, &mut dialog, None, false);
                        });
                    },
                );
                (output, action)
            };
            let (initial, action) = render(Vec::new());
            assert!(action.is_none());
            let point = painted_text_position(&initial, label);
            assert!(screen.contains(point));
            let (_, action) = render(click_at(point));
            assert_eq!(
                matches!(action, Some(Action::OpenFile)),
                target == Screen::Guide
            );
            assert!(dialog.screen == target);
            assert_eq!(dialog.from_guide, target != Screen::Guide);
        }
    }
}
