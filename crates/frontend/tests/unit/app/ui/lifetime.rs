use super::*;
use crate::app::{App, Store};
use chad::{Config, HeadlessCtx, Selection, TextInputEvent, TextSplice};
use sanscale::{Rect, Vec2};
use std::sync::Arc;

struct Harness {
    app: App,
    ctx: HeadlessCtx,
    _dir: tempfile::TempDir,
}
impl Harness {
    fn new(mobile: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let size = if mobile { (360, 720) } else { (1000, 800) };
        let ctx =
            HeadlessCtx::new(&Config { size, device_limits: crate::desktop::limits(), ..Default::default() }).unwrap();
        let mut app = App::new(&ctx, Store::open(dir.path().into()).unwrap(), Arc::new(|| {}), mobile).unwrap();
        app.back();
        crate::demo::populate(&mut app.controller).unwrap();
        app.tick(0.);
        app.root.workspace.show_chats = false;
        Self { app, ctx, _dir: dir }
    }
    fn frame(&mut self) {
        self.app.tick(0.);
        self.app.frame(&self.ctx, self.ctx.view());
    }
}
fn center(r: Rect) -> Vec2 {
    Vec2::new(r.x + r.width / 2., r.y + r.height / 2.)
}

#[test]
fn retained_messages_keep_identity_on_streaming_and_prepend_but_not_source_replacement() {
    let mut h = Harness::new(false);
    let template = h.app.controller.chats["demo"].feed.events.values().next().unwrap().clone();
    let chat = h.app.controller.chats.get_mut("demo").unwrap();
    chat.feed.events.clear();
    for order in 0..120 {
        let mut event = template.clone();
        event.id = format!("row-{order}");
        event.entry_id = event.id.clone();
        event.order = order + 1;
        event.text = format!("Message {order}");
        chat.feed.events.insert(order + 1, event);
    }
    let events = chat.feed.events.values().cloned().collect();
    chat.feed = crate::feed::Feed::default();
    h.app.controller.preview("demo", events, Default::default(), None).unwrap();
    h.frame();
    let row =
        h.app.root.workspace.chat.transcript.rows.iter().find(|r| r.key == "demo/row-119").unwrap();
    let target = row.control.target;
    let measured = h.app.services.renderer.message_measurements;
    h.frame();
    assert_eq!(h.app.services.renderer.message_measurements, measured, "Idle redraw must not remeasure all loaded messages");
    assert!(h.app.root.workspace.chat.transcript.rows.len() < 40, "Only overscan rows own interaction widgets");
    let chat = h.app.controller.chats.get_mut("demo").unwrap();
    chat.feed.events.get_mut(&120).unwrap().text.push_str(" streamed");
    let mut prepended = template;
    prepended.id = "prepended".into(); prepended.order = 0;
    let mut events = vec![prepended]; events.extend(chat.feed.events.values().cloned());
    h.app.controller.preview("demo", events, Default::default(), None).unwrap();
    h.frame();
    let row =
        h.app.root.workspace.chat.transcript.rows.iter().find(|r| r.key == "demo/row-119").unwrap();
    assert_eq!(row.control.target, target);
    assert!(h.app.services.renderer.message_measurements - measured < 10, "Only changed or newly mounted text is measured");
    let p = center(crate::render::intersect(row.control.rect.unwrap(), row.control.clip));
    h.app.press(1, p, true);
    assert_eq!(h.app.ui.capture.unwrap().target, target);
    h.app.controller.account.source_lineage = Some("replacement-history".into());
    h.app.release(1, p); // no frame can mediate the source fence
    assert!(h.app.ui.capture.is_none());
    assert!(h.app.root.menu.is_none());
    h.frame();
    let replacement =
        h.app.root.workspace.chat.transcript.rows.iter().find(|r| r.key == "demo/row-119").unwrap();
    assert_ne!(replacement.control.target, target);
}

#[test]
fn viewport_disk_hydration_schedules_a_redraw_without_network_or_input() {
    for mobile in [false, true] {
        let mut h = Harness::new(mobile);
        let template = h.app.controller.chats["demo"].feed.events.values().next().unwrap().clone();
        let events = (0..80).map(|order| {
            let mut e = template.clone();
            e.id = format!("cached-{order:03}"); e.entry_id = e.id.clone(); e.order = order;
            e.text = format!("Cached message {order}"); e.attachment = None;
            if order < 50 && order != 10 { e.text.push_str(&"\n\nA taller cached paragraph.".repeat(4)); }
            e.kind = tau_net::EventKind::Text;
            e.role = tau_net::EventRole::Assistant;
            e.origin = Default::default();
            e
        }).collect();
        h.app.controller.preview("demo", events, Default::default(), None).unwrap();
        // Reopen the committed replica through the production cold-view path,
        // rather than the offline fixture's all-resident seed projection.
        h.app.controller.chats.get_mut("demo").unwrap().feed = crate::feed::Feed::default();
        h.app.controller.ensure_chat("demo").unwrap();
        h.app.controller.chats.get_mut("demo").unwrap().local.position = crate::store::Position {
            follow: false, key: Some("demo/cached-010".into()), offset: 0.,
        };
        h.app.root.workspace.chat.transcript = transcript::Transcript::new();
        assert!(h.app.controller.chats["demo"].feed.bodies["cached-010"].missing());
        h.frame(); // Paint the placeholder, then resolve its viewport from disk.
        assert_eq!(h.app.controller.chats["demo"].feed.event("cached-010").unwrap().text, "Cached message 10");
        assert!(h.app.tick(0.), "A paint-time cache projection must schedule the frame that replaces Loading");
        h.app.frame(&h.ctx, h.ctx.view());
        assert_eq!(h.app.services.renderer.messages["demo/cached-010"].source, "Cached message 10");
        let mut frames = 1;
        loop {
            let transcript = &h.app.root.workspace.chat.transcript;
            let anchor = transcript.placed.iter().find(|p| p.key == "demo/cached-010").unwrap();
            assert!((anchor.top - transcript.scroll.value).abs() < 0.1, "Cached height changes must keep the same reading anchor");
            assert_eq!(h.app.controller.chats["demo"].local.position.key.as_deref(), Some("demo/cached-010"));
            assert!(!h.app.controller.chats["demo"].local.position.follow);
            if !h.app.tick(0.) { break; }
            frames += 1;
            assert!(frames <= 4, "A settled viewport must not introduce a redraw loop");
            h.app.frame(&h.ctx, h.ctx.view());
        }
    }
}

#[test]
fn hidden_transcript_cannot_receive_release_or_context_before_another_frame() {
    let mut h = Harness::new(false);
    h.frame();
    let row = h.app.root.workspace.chat.transcript.rows.iter().find(|r| r.control.rect.is_some()).unwrap();
    let p = center(crate::render::intersect(row.control.rect.unwrap(), row.control.clip));
    h.app.press(4, p, true);
    assert!(h.app.ui.capture.is_some());
    h.app.key("Space", true, false);
    assert!(h.app.root.workspace.chat.code.view.as_ref().unwrap().search.is_some());
    assert!(h.app.ui.capture.is_none());
    h.app.release(4, p);
    h.app.context_at(p);
    assert!(h.app.root.menu.is_none(), "Old transcript geometry is not an active scope");
    h.app.input("src");
    assert_eq!(h.app.root.workspace.chat.code.view.as_ref().unwrap().search.as_ref().unwrap().editor.value, "src");
}

#[test]
fn code_search_inline_session_survives_insets_but_not_detachment() {
    let mut h = Harness::new(true);
    h.frame();
    h.app.key("Space", true, false);
    h.frame();
    let input = {
        let (state, _) = h.app.native_input().unwrap();
        let len = h.app.root.workspace.chat.code.view.as_ref().unwrap().search.as_ref().unwrap().editor.value.len();
        (state.id, state.revision, len)
    };
    h.app.resize((360, 360), 1., Vec2::new(0., 0.));
    h.frame();
    let resized = h.app.native_input().unwrap().0.id;
    assert_eq!(input.0, resized);
    let edit = || TextInputEvent {
        id: input.0,
        generation: input.1,
        splice: Some(TextSplice { range: 0..input.2, replacement: "main.rs".into() }),
        selection: Selection::new(7, 7),
        composition: None,
    };
    h.app.native_edit(edit());
    assert_eq!(h.app.root.workspace.chat.code.view.as_ref().unwrap().search.as_ref().unwrap().editor.value, "main.rs");
    h.app.back();
    h.app.native_edit(edit());
    assert!(h.app.native_input().is_none());
    assert!(h.app.controller.selected().unwrap().local.draft.is_empty());
}

#[test]
fn claimed_text_selection_is_not_taken_by_its_scroll_parent() {
    let mut h = Harness::new(false);
    h.app.with_ui(|_, cx| {
        let mut field =
            controls::TextField::new(Id::new(), "Text", crate::editor::Editor::new("select these words".into()));
        let mut scroll = scroll::ScrollState::new(Id::new(), false);
        scroll.rect = Rect::new(0., 0., 300., 300.);
        scroll.max = 1000.;
        let mut layer = crate::render::Layer::default();
        field.visit_perframe(
            &mut Frame { layer: &mut layer, bounds: Rect::new(10., 10., 250., 100.), clip: scroll.rect },
            cx,
        );
        for event in [
            Event::Down { pointer: 8, point: Vec2::new(30., 40.), touch: false },
            Event::Move { pointer: 8, point: Vec2::new(120., 10.) },
        ] {
            let child = field.handle_event(&event, cx);
            scroll.event(&event, child, cx);
        }
        assert_eq!(cx.ui.capture.unwrap().target, field.control.target);
        assert!(cx.ui.capture.unwrap().claimed);
        assert_eq!(scroll.value, 0.);
    });
}

#[test]
fn operation_validation_feedback_is_painted_inside_the_opaque_form() {
    let mut h = Harness::new(false);
    h.app.open_ui(DialogSpec::Operation(Operation::Refresh)).unwrap();
    h.frame();
    h.app.key("a", true, false);
    h.app.key("Backspace", false, false);
    h.frame();
    let before = h.ctx.read_rgba8().unwrap();
    let button = center(h.app.root.dialog.as_ref().unwrap().button("Refresh").unwrap());
    h.app.press(1, button, false);
    h.app.release(1, button);
    h.frame();
    assert!(h.app.root.dialog.is_some());
    assert!(h.app.controller.notice.as_ref().unwrap().contains("provider name"));
    assert!(h.app.root.notice.body.rect.is_none(), "No click-through popup under the form");
    assert_ne!(before, h.ctx.read_rgba8().unwrap(), "Validation is visibly painted, not just stored");
}

#[test]
fn captured_transcript_release_crosses_a_sibling_attachment_backdrop() {
    let mut h = Harness::new(false);
    h.app.root.workspace.attachments.show = true;
    h.frame();
    let row = h
        .app
        .root
        .workspace
        .chat
        .transcript
        .rows
        .iter()
        .find(|r| matches!(r.item, message_row::ItemId::Message(_)) && r.control.rect.is_some())
        .unwrap();
    let point = center(crate::render::intersect(row.control.rect.unwrap(), row.control.clip));
    h.app.press(30, point, false);
    assert!(h.app.root.workspace.chat.transcript.selecting);
    let other = center(h.app.root.workspace.attachments.scroll.rect);
    h.app.motion(30, other);
    h.app.release(31, other);
    assert_eq!(h.app.ui.capture.unwrap().pointer, 30, "Another contact cannot end the gesture");
    h.app.release(30, other);
    assert!(!h.app.root.workspace.chat.transcript.selecting, "The owning leaf receives release outside its pane");
    assert!(h.app.ui.capture.is_none());
}

#[test]
fn a_download_notice_waits_for_the_form_without_an_expired_wake_loop() {
    let mut h = Harness::new(false);
    h.frame();
    let notice = crate::notice::Notice::download("Saved download".into(), h.app.export_target("demo", "entry-1"));
    h.app.controller.notice = Some(notice.clone());
    h.frame();
    assert!(h.app.root.notice.popup.visible());
    h.app.open_ui(DialogSpec::Topic(TopicEdit::New)).unwrap();
    h.frame();
    h.app.input("Unsaved topic");
    assert!(
        h.app.root.notice.popup.remaining(std::time::Instant::now() + std::time::Duration::from_secs(60)).is_none()
    );
    assert_eq!(h.app.controller.notice, Some(notice.clone()));
    h.app.back();
    h.frame();
    assert!(h.app.root.notice.popup.visible(), "The destination can still be followed when the form closes");
    assert_eq!(h.app.controller.notice, Some(notice));
}

#[test]
fn opaque_dialog_covers_the_workspace_not_just_its_shapes() {
    for mobile in [false, true] {
        let mut h = Harness::new(mobile);
        h.app.root.workspace.show_chats = true;
        h.frame();
        let rect = h.app.root.workspace.sidebar.controls.items.iter()
            .find(|(_, _, choice)| matches!(choice, super::sidebar::Choice::Settings))
            .unwrap().1.control.rect.unwrap();
        let point = center(rect);
        h.app.press(1, point, mobile); h.app.release(1, point);
        h.frame();
        assert!(matches!(h.app.root.dialog, Some(Dialog::Connection(_))));
        let actual = h.ctx.read_rgba8().unwrap();
        // An opaque dialog must look identical with or without the workspace's
        // text, icons and shapes beneath it. No sidebar coordinates or glyph pixels.
        let bounds = Rect::new(0., 0., h.ctx.size().0 as f32, h.ctx.size().1 as f32);
        let mut layer = crate::render::Layer::default();
        h.app.with_ui(|root, cx| root.dialog.as_mut().unwrap().visit_perframe(
            &mut Frame { layer: &mut layer, bounds, clip: bounds }, cx));
        h.app.services.renderer.draw(&h.ctx, h.ctx.view(), &[layer]);
        assert!(actual == h.ctx.read_rgba8().unwrap(), "Opaque dialog leaked lower content (mobile={mobile})");
    }
}

#[test]
fn ordered_surfaces_keep_alpha_and_inherited_clips() {
    use crate::{icons::Icon, render::{Layer, color, contains}};
    let h = &mut Harness::new(false);
    let renderer = &mut h.app.services.renderer;
    let bounds = Rect::new(20., 20., 160., 80.);
    let clip = Rect::new(bounds.x, bounds.y, bounds.width / 2., bounds.height);
    let mut layer = Layer::default();
    layer.rect(bounds, color(0xff0000));
    renderer.label(&mut layer, "Lower text", bounds, 20., color(0xffffff), false);
    renderer.icon(&h.ctx, &mut layer, Icon::Gear,
        Rect::new(bounds.x + 10., bounds.y + 35., 32., 32.), 0xffffff);
    renderer.draw(&h.ctx, h.ctx.view(), std::slice::from_ref(&layer));
    let before = h.ctx.read_rgba8().unwrap();
    layer.with_clip(clip, |layer| {
        layer.above();
        layer.rect(bounds, color(0x0000ff));
        layer.above();
        layer.rect(bounds, sanscale::Color([1., 0., 0., 0.5]));
    });
    renderer.draw(&h.ctx, h.ctx.view(), &[layer]);
    let after = h.ctx.read_rgba8().unwrap();
    let width = h.ctx.size().0 as usize;
    let sample = &after[((clip.y as usize + 1) * width + clip.x as usize + 1) * 4..][..4];
    assert!(sample[0] > 0 && sample[2] > 0 && sample[1] == 0, "alpha keeps both upper red and lower blue");
    for (i, (old, new)) in before.chunks_exact(4).zip(after.chunks_exact(4)).enumerate() {
        let inside = contains(clip, Vec2::new((i % width) as f32 + 0.5, (i / width) as f32 + 0.5));
        assert_eq!(new, if inside { sample } else { old }, "surface order or inherited clip at pixel {i}");
    }
}

#[test]
fn selection_follows_scrolled_text_and_tail_returns_to_latest() {
    let mut h = Harness::new(false);
    let mut event = h.app.controller.chats["demo"].feed.events.values().next().unwrap().clone();
    event.text = (0..120).map(|i| format!("Selectable paragraph {i}.\n\n")).collect();
    event.attachment = None;
    h.app.controller.preview("demo", vec![event], Default::default(), None).unwrap();
    h.frame();
    h.app.with_ui(|root, cx| {
        root.workspace.chat.transcript.scroll.set(0.);
        root.workspace.chat.transcript.remember_scroll(cx);
    });
    h.frame();
    let viewport = h.app.root.workspace.chat.transcript.scroll.rect;
    let start = Vec2::new(viewport.x + viewport.width / 2., viewport.y + 40.);
    let end = Vec2::new(start.x, viewport.y + viewport.height - 2.);
    h.app.press(1, start, false);
    h.app.motion(1, end);
    let before = h.app.services.renderer.selected_text().unwrap();
    let scroll = h.app.root.workspace.chat.transcript.scroll.value;
    for _ in 0..16 {
        h.app.update_widgets(0.05);
        h.frame();
    }
    assert!(h.app.root.workspace.chat.transcript.scroll.value > scroll);
    let renderer = &h.app.services.renderer;
    assert!(renderer.selection.as_ref().unwrap().focus == renderer.nearest_text(end).unwrap(),
        "Stationary selection must follow the newly placed text");
    let selected = renderer.selected_text().unwrap();
    assert!(selected.starts_with(&before) && selected.len() > before.len());
    h.app.release(1, end);
    h.app.key("c", true, false);
    assert!(h.app.actions().iter().any(|a| matches!(a, crate::app::PlatformAction::Copy(text) if text == &selected)));
    let tail = h.app.root.workspace.chat.composer.controls.items.iter()
        .find(|(_, _, choice)| matches!(choice, super::composer::Choice::Tail)).unwrap().1.control.rect.unwrap();
    h.app.press(2, center(tail), false);
    h.app.release(2, center(tail));
    h.frame();
    assert!(h.app.controller.chats["demo"].local.position.follow);
    let scroll = &h.app.root.workspace.chat.transcript.scroll;
    assert_eq!(scroll.value, scroll.max);
}

#[test]
fn idle_wheel_undocks_tail_and_animates_without_unrelated_wakes() {
    use std::time::Duration;
    for scale in [1., 2.5] {
        let mut h = Harness::new(false);
        h.app.resize(h.ctx.size(), scale, Vec2::new(0., 0.));
        let mut event = h.app.controller.chats["demo"].feed.events.values().next().unwrap().clone();
        event.role = tau_net::EventRole::Assistant;
        event.phase = tau_net::EventPhase::Live;
        event.text = (0..80).map(|i| format!("Scrolling paragraph {i}.\n\n")).collect();
        event.attachment = None;
        h.app.controller.preview("demo", vec![event.clone()], Default::default(), None).unwrap();
        h.frame();
        let point = center(h.app.root.workspace.chat.transcript.scroll.rect);
        h.app.hover(Some(point));
        h.frame();
        assert!(!h.app.tick(0.), "The viewport must really be idle before wheel input");
        assert!(!h.app.needs_redraw());
        let bottom = h.app.root.workspace.chat.transcript.scroll.max;
        assert!(bottom > h.app.root.workspace.chat.transcript.scroll.rect.height);
        assert_eq!(h.app.root.workspace.chat.transcript.scroll.value, bottom);
        assert!(h.app.controller.chats["demo"].local.position.follow);
        let before = h.ctx.read_rgba8().unwrap();
        let measured = h.app.services.renderer.message_measurements;

        h.app.wheel(-48. * scale, false, point);
        assert!(h.app.needs_redraw(), "OnDemand must schedule the first wheel frame, not wait for network/hover/timer activity");
        assert!(!h.app.controller.chats["demo"].local.position.follow, "Wheel input must undock before any live reflow");
        h.app.wheel(-48. * scale, false, point);
        let target = bottom - 96. * scale;
        assert_eq!(h.app.root.workspace.chat.transcript.scroll.motion.wheel.unwrap().0, target, "Wheel bursts still accumulate");
        h.app.root.workspace.chat.transcript.scroll.motion.wheel.as_mut().unwrap().1 -= Duration::from_millis(16);
        assert!(h.app.tick(1. / 60.));
        let first = h.app.root.workspace.chat.transcript.scroll.value;
        assert!(target < first && first < bottom, "The first scheduled frame must advance the existing easing filter");
        h.app.frame(&h.ctx, h.ctx.view());
        assert!((h.app.root.workspace.chat.transcript.scroll.value - first).abs() < 0.1, "Placement must not snap back to the tail");
        assert_ne!(before, h.ctx.read_rgba8().unwrap(), "The first frame must visibly scroll");
        assert_eq!(h.app.services.renderer.message_measurements, measured, "Scrolling must reuse measured text");

        event.text.push_str("A newly streamed paragraph.\n\n");
        h.app.controller.preview("demo", vec![event], Default::default(), None).unwrap();
        h.app.frame(&h.ctx, h.ctx.view());
        assert!(h.app.root.workspace.chat.transcript.scroll.max > bottom);
        assert!((h.app.root.workspace.chat.transcript.scroll.value - first).abs() < 0.1, "Live reflow must retain the reading anchor");
        assert!((h.app.root.workspace.chat.transcript.scroll.motion.wheel.unwrap().0 - target).abs() < 0.1);
        for _ in 0..12 {
            if let Some((_, last)) = &mut h.app.root.workspace.chat.transcript.scroll.motion.wheel {
                *last -= Duration::from_millis(100);
            }
            if h.app.tick(0.1) { h.app.frame(&h.ctx, h.ctx.view()); }
        }
        assert!(h.app.root.workspace.chat.transcript.scroll.motion.wheel.is_none());
        assert!((h.app.root.workspace.chat.transcript.scroll.value - target).abs() < 0.1);
        assert!(!h.app.controller.chats["demo"].local.position.follow);
        assert!(!h.app.tick(0.), "Settled scrollback must return to on-demand idle");

        h.app.wheel(h.app.root.workspace.chat.transcript.scroll.max, false, point);
        assert!(h.app.needs_redraw(), "Wheel input from idle scrollback must wake too");
        for _ in 0..16 {
            if let Some((_, last)) = &mut h.app.root.workspace.chat.transcript.scroll.motion.wheel {
                *last -= Duration::from_millis(100);
            }
            if h.app.tick(0.1) { h.app.frame(&h.ctx, h.ctx.view()); }
        }
        let scroll = &h.app.root.workspace.chat.transcript.scroll;
        assert!(scroll.motion.wheel.is_none());
        assert_eq!(scroll.value, scroll.max);
        assert!(h.app.controller.chats["demo"].local.position.follow, "Settling at the bottom must restore tail-follow");
        assert!(!h.app.tick(0.), "Tail-follow must not acquire a perpetual redraw loop");
    }
}

#[test]
fn a_consumed_long_press_tick_does_not_starve_sibling_motion() {
    let mut h = Harness::new(false);
    let chat = h.app.controller.chats.get_mut("demo").unwrap();
    let mut event = chat.feed.events.values().next().unwrap().clone();
    event.text = "A scrolling transcript paragraph.\n\n".repeat(120);
    event.attachment = None;
    h.app.controller.preview("demo", vec![event], Default::default(), None).unwrap();
    h.frame();
    h.app.with_ui(|root, cx| {
        root.workspace.chat.transcript.scroll.set(0.);
        root.workspace.chat.transcript.remember_scroll(cx);
    });
    h.frame();
    h.app.wheel(200., false, center(h.app.root.workspace.chat.transcript.scroll.rect));
    h.app.root.workspace.chat.transcript.scroll.motion.wheel.as_mut().unwrap().1 -= std::time::Duration::from_millis(100);
    let point = center(h.app.root.workspace.chat.header.title.rect.unwrap());
    h.app.press(41, point, true);
    h.app.ui.capture.as_mut().unwrap().started -= std::time::Duration::from_millis(500);
    let before = h.app.root.workspace.chat.transcript.scroll.value;
    h.app.update_widgets(0.05);
    assert!(h.app.root.menu.is_some(), "The header consumes its held-touch update");
    assert!(h.app.root.workspace.chat.transcript.scroll.value > before, "That consumption cannot skip the body update");
}

#[test]
fn tool_body_keeps_its_native_interest_when_heading_leaves_overscan() {
    use tau_net::{EventKind, EventRole, EventPhase};
    let mut h = Harness::new(false);
    let mut source = crate::replica::tests::Fixture::new();
    let mut tool = h.app.controller.chats["demo"].feed.events.values().next().unwrap().clone();
    tool.id = "native-tool".into(); tool.entry_id = tool.id.clone();
    tool.role = EventRole::Assistant; tool.kind = EventKind::Tool; tool.phase = EventPhase::Saved;
    tool.tool_call_id = Some("provider-id:Input:text".into()); tool.tool_name = Some("bash".into());
    tool.text = "A streamed input line.\n".repeat(3000); tool.attachment = None;
    let input = format!("{}/input", tool.id);
    let mut metadata = tool.clone(); metadata.text.clear();
    source.put(&tool.id, None, 0, tau_net::blocks::BlockKind::Tool, serde_json::json!({"event": metadata}), b"");
    source.put(&input, Some(&tool.id), 0, tau_net::blocks::BlockKind::Code,
        serde_json::json!({"inputFor": tool.id, "label": "Input", "language": "json"}), tool.text.as_bytes());
    source.page(None, None); source.page(Some(&tool.id), None);
    assert!(source.chunk(&input)); // Only the first verified chunk is resident.
    let mut session = h.app.controller.account.sessions[0].clone(); session.id = "chat".into();
    h.app.controller.account.sessions.push(session); h.app.controller.select("chat").unwrap();
    h.app.controller.account.source_lineage = Some(source.lineage.clone());
    let chat = h.app.controller.chats.get_mut("chat").unwrap();
    chat.feed.native_view(source.cache.preview("chat", None).unwrap().unwrap()).unwrap();
    chat.local.expansion.extend([("details:native-tool".into(), true), ("tool:native-tool".into(), true), ("tool:native-tool:Input".into(), true)]);
    chat.reconcile();
    h.frame();
    h.app.with_ui(|root, cx| {
        let transcript = &mut root.workspace.chat.transcript;
        transcript.scroll.value = transcript.scroll.max / 2.;
        transcript.remember_scroll(cx);
    });
    h.frame();
    let transcript = &h.app.root.workspace.chat.transcript;
    assert!(transcript.placed.iter().filter(|p| p.key == "chat/tool:native-tool").all(|p| p.top < transcript.scroll.value), "The tool heading is above the viewport");
    let chat = &h.app.controller.chats["chat"];
    let plan = source.cache.plan_visible("chat", &chat.local, &[], Some(&transcript.interests)).unwrap();
    let (_, head) = plan.blocks.iter().find(|(id, _)| id == &input).expect("Visible input must request its native body");
    let (_, length, _, cached) = head.unwrap(); assert!(cached < length);
    source.body(&input);
    assert_eq!(source.cache.snapshot("chat").unwrap().unwrap().events.iter().find(|e| e.id == tool.id).unwrap().text, tool.text);
}

#[test]
fn native_handoff_keeps_the_actual_message_control_and_authored_text() {
    let mut h = Harness::new(false);
    let mut source = crate::replica::tests::Fixture::new();
    let mut session = h.app.controller.account.sessions[0].clone(); session.id = "chat".into();
    h.app.controller.account.sessions.push(session); h.app.controller.select("chat").unwrap();
    h.app.controller.account.source_lineage = Some(source.lineage.clone());
    h.app.controller.draft("One **authored** message".into()).unwrap(); h.app.controller.send_prompt().unwrap();
    let request = h.app.controller.chats["chat"].local.pending[0].request.id.clone();
    let key = format!("message:chat:{request}");
    h.frame();
    let target = h.app.root.workspace.chat.transcript.rows.iter().find(|r| r.key == key).unwrap().control.target;
    let meta = serde_json::json!({"event":{"id":"canonical","entryId":"canonical","order":0,"phase":"saved",
        "origin":{"requestId":request},"role":"user","kind":"text","text":"","isError":false}});
    source.put("canonical", None, 0, tau_net::blocks::BlockKind::Text, meta, b"One **authored** message");
    source.page(None, None); source.body("canonical");
    let chat = h.app.controller.chats.get_mut("chat").unwrap();
    let delivered = chat.feed.native_view(source.cache.snapshot("chat").unwrap().unwrap()).unwrap();
    chat.local.reconcile_complete(&chat.feed.queue, &delivered, &chat.feed.incomplete); chat.reconcile();
    h.frame();
    let transcript = &h.app.root.workspace.chat.transcript;
    assert_eq!(transcript.rows.iter().find(|r| r.key == key).unwrap().control.target, target);
    assert_eq!(h.app.services.renderer.messages[&key].source, crate::app::literal("One **authored** message"));
    assert!(transcript.interests.contains("canonical"));
}

#[test]
fn failed_run_header_opens_the_full_reason_without_resuming_or_submitting() {
    for mobile in [false, true] {
        let mut h = Harness::new(mobile);
        let reason = "Context compaction failed; history is unchanged. The provider connection was interrupted.";
        h.app.controller.epoch = Some(1);
        let session = h.app.controller.account.sessions.iter_mut().find(|s| s.id == "demo").unwrap();
        session.status = tau_net::SessionStatus::Error;
        session.detail = Some(reason.into());
        h.app.controller.chats.get_mut("demo").unwrap().feed.queue.paused = true;
        h.frame();
        let pending = h.app.controller.chats["demo"].local.pending.len();
        let p = center(h.app.root.workspace.chat.header.title.rect.unwrap());
        h.app.press(1,p,mobile); h.app.release(1,p);
        assert_eq!(h.app.controller.notice.as_deref(),Some(reason));
        assert!(h.app.controller.chats["demo"].feed.queue.paused);
        assert_eq!(h.app.controller.chats["demo"].local.pending.len(),pending,"Reading an error is not a Resume or prompt");
        h.app.controller.notice = None;
        h.app.controller.account.sessions.iter_mut().find(|s| s.id == "demo").unwrap().status = tau_net::SessionStatus::Running;
        h.frame(); h.app.press(2,p,mobile); h.app.release(2,p);
        assert!(h.app.controller.notice.is_none(),"A stale error detail cannot be opened after the run restarts");
    }
}

#[test]
fn real_touch_fling_keeps_the_reading_anchor_and_stops_on_a_new_touch() {
    use std::time::Duration;
    for scale in [1., 2.5] {
        let mut h = Harness::new(true);
        h.app.resize(h.ctx.size(), scale, Vec2::new(0., 0.));
        let mut event = h.app.controller.chats["demo"].feed.events.values().next().unwrap().clone();
        event.role = tau_net::EventRole::Assistant;
        event.phase = tau_net::EventPhase::Live;
        event.attachment = None;
        event.text = "A paragraph for a moving reading anchor.\n\n".repeat(150);
        h.app.controller.preview("demo", vec![event.clone()], Default::default(), None).unwrap();
        h.frame();
        h.app.with_ui(|root, cx| {
            let transcript = &mut root.workspace.chat.transcript;
            transcript.scroll.set(transcript.scroll.max / 2.);
            transcript.remember_scroll(cx);
        });
        h.frame();
        let viewport = h.app.root.workspace.chat.transcript.scroll.rect;
        let start = Vec2::new(viewport.x + 4. * scale, viewport.y + viewport.height / 2.);
        h.app.press(91, start, true);
        let mut end = start;
        for i in 1..=3 {
            std::thread::sleep(Duration::from_millis(16));
            end.y = start.y - i as f32 * 24. * scale;
            h.app.motion(91, end);
        }
        h.app.motion(91, Vec2::new(end.x, end.y - 0.1 * scale));
        h.app.release(91, end);
        let released = h.app.root.workspace.chat.transcript.scroll.value;
        assert!(h.app.root.workspace.chat.transcript.scroll.motion.active());
        assert!(h.app.needs_redraw());
        assert!(h.app.tick(0.), "A zero-time first frame cannot kill touch momentum");
        h.app.frame(&h.ctx, h.ctx.view());
        let before = h.ctx.read_rgba8().unwrap();
        assert!(h.app.tick(1. / 60.));
        h.app.frame(&h.ctx, h.ctx.view());
        assert!(h.app.root.workspace.chat.transcript.scroll.value > released);
        assert_ne!(before, h.ctx.read_rgba8().unwrap(), "Momentum must be visible, not just a stored velocity");
        assert!(!h.app.controller.chats["demo"].local.position.follow);

        let reading = h.app.root.workspace.chat.transcript.scroll.value;
        event.text.push_str("A streamed paragraph during the fling.\n\n");
        h.app.controller.preview("demo", vec![event], Default::default(), None).unwrap();
        h.app.frame(&h.ctx, h.ctx.view());
        assert!((h.app.root.workspace.chat.transcript.scroll.value - reading).abs() < 0.1);
        assert!(h.app.root.workspace.chat.transcript.scroll.motion.active(), "Reflow preserves the fling as well as the anchor");
        h.app.press(92, start, true);
        assert!(!h.app.root.workspace.chat.transcript.scroll.motion.active(), "Touching catches the moving content immediately");
        h.app.release(92, start);
        h.app.tick(0.2);
        assert!((h.app.root.workspace.chat.transcript.scroll.value - reading).abs() < 0.1);
        assert!(h.app.actions().is_empty());
    }
}
