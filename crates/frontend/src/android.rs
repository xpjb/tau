use crate::{
    app::{App, PlatformAction},
    store::Store,
};
use chad::android::{Config, Ctx};
use chad::{
    MobileEvent, PhysicalRect, TextInputOptions, wgpu,
    winit::{
        event::{ButtonSource, PointerKind, PointerSource, WindowEvent},
        keyboard::{Key, ModifiersState, NamedKey},
        text_input::{TextInputRequest, TextInputResponse, TextInputSessionId},
        window::Window,
    },
};
use jni::{
    EnvUnowned, JavaVM,
    errors::ThrowRuntimeExAndDefault,
    objects::{Global, JClass, JObject, JString, JValue},
    sys::jint,
};
use sanscale::Vec2;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Instant,
};

enum NativeEvent {
    File(PathBuf, String),
    Paste(u64, String),
    Saved(String, Result<crate::store::SavedDownload, String>),
    Missing(String, String, String, String),
    Error(String),
}
struct Runtime {
    window: Weak<dyn Window>,
    events: Vec<NativeEvent>,
}
struct ActivityBridge {
    vm: JavaVM,
    activity: Global<JObject<'static>>,
}
static DATA_ROOT: OnceLock<PathBuf> = OnceLock::new();
static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);
static ACTIVITY: Mutex<Option<ActivityBridge>> = Mutex::new(None);

fn queue(event: NativeEvent) {
    if let Ok(mut guard) = RUNTIME.lock()
        && let Some(rt) = guard.as_mut()
    {
        rt.events.push(event);
        if let Some(w) = rt.window.upgrade() {
            w.request_redraw();
        }
    }
}
fn java(
    call: impl for<'local> FnOnce(
        &mut jni::Env<'local>,
        &JObject<'local>,
    ) -> jni::errors::Result<()>,
) -> Result<(), String> {
    let guard = ACTIVITY.lock().map_err(|_| "Android bridge lock poisoned".to_owned())?;
    let bridge = guard.as_ref().ok_or_else(|| "Android activity unavailable".to_owned())?;
    bridge
        .vm
        .attach_current_thread(|env| call(env, bridge.activity.as_obj()))
        .map_err(|error| format!("Android action: {error}"))
}

struct Android {
    app: App,
    startup: Option<Instant>,
    import_scope: Option<(String, String)>,
    modifiers: ModifiersState,
    touches: HashSet<u64>,
    input: Option<(u64, u64)>,
    last_input_key: Option<(u64, u64, TextInputOptions)>,
    last_caret: Option<PhysicalRect>,
    input_menu: bool,
}
impl Android {
    fn sync_input(&mut self, ctx: &mut Ctx) {
        let (next, result) = match self.app.native_input() {
            Some((mut input, request)) => {
                let next = Some((input.id, request));
                let show = self.input != next;
                let key = (input.id, input.revision, input.options);
                let caret_needed = show || self.input_menu || self.last_input_key != Some(key)
                    || self.app.has_native_selection();
                if !caret_needed && let Some(prev) = self.last_caret {
                    input.caret_rect = prev;
                } else {
                    self.last_caret = Some(input.caret_rect);
                    self.last_input_key = Some(key);
                }
                let result = ctx.set_text_input(input)
                    .and_then(|_| if show { ctx.show_keyboard() } else { Ok(()) });
                (next, result)
            }
            None if self.input.is_some() => {
                self.last_input_key = None;
                self.last_caret = None;
                (None, ctx.clear_text_input())
            }
            None => (None, Ok(())),
        };
        match result {
            Ok(()) => self.input = next,
            Err(error) => self.app.report(Err(anyhow::Error::msg(error))),
        }
    }
    fn layout(&mut self, ctx: &Ctx) {
        let visible = ctx.mobile_viewport().visible;
        if visible.width > 0. && visible.height > 0. {
            self.app.resize(
                (visible.width as u32, visible.height as u32),
                ctx.scale_factor() as f32,
                Vec2::new(visible.x, visible.y),
            );
        }
    }
    fn native_events(&mut self) {
        let events = RUNTIME
            .lock()
            .ok()
            .and_then(|mut g| g.as_mut().map(|r| std::mem::take(&mut r.events)))
            .unwrap_or_default();
        for event in events {
            match event {
                NativeEvent::Paste(token, text) => self.app.paste(token, text),
                NativeEvent::File(path, name) => {
                    let result = if let Some((identity, session)) = self.import_scope.take() {
                        self.app
                            .controller
                            .attach_to(&identity, &session, &path, Some(&name))
                    } else {
                        Err(anyhow::anyhow!(
                            "File picker context expired; choose the file again"
                        ))
                    };
                    self.app.report(result);
                    let _ = std::fs::remove_file(path);
                }
                NativeEvent::Saved(key, result) => self.app.complete_save(&key, result),
                NativeEvent::Missing(identity, lineage, session, entry) => {
                    let result = self.app.controller.forget_download_for(&identity, &lineage, &session, &entry);
                    self.app.report(result.and_then(|_| Err(anyhow::anyhow!("The downloaded file no longer exists. Download it again."))));
                }
                NativeEvent::Error(error) => self.app.report(Err(anyhow::anyhow!(error))),
            }
        }
    }
    fn actions(&mut self, ctx: &mut Ctx) {
        for action in self.app.actions() {
            let save_key = match &action { PlatformAction::SaveDownload { key, .. } => Some(key.clone()), _ => None };
            let result = match action {
                PlatformAction::InputMenu => { self.input_menu = true; Ok(()) }
                PlatformAction::Haptic => ctx.selection_haptic(),
                PlatformAction::Background => ctx.move_task_to_back(),
                PlatformAction::PickFile { identity, session } => {
                    self.import_scope = Some((identity, session));
                    java(|env, activity| {
                        env.call_method(activity, jni::jni_str!("pickFile"), jni::jni_sig!("()V"), &[])?;
                        Ok(())
                    })
                }
                PlatformAction::Paste { token } => java(|env, activity| {
                    env.call_method(activity, jni::jni_str!("paste"), jni::jni_sig!("(J)V"), &[JValue::Long(token as i64)])?;
                    Ok(())
                }),
                PlatformAction::Copy(text) => java(|env, activity| {
                    let text = env.new_string(text)?;
                    env.call_method(activity, jni::jni_str!("copy"), jni::jni_sig!("(Ljava/lang/String;)V"), &[JValue::Object(&text)])?;
                    Ok(())
                }),
                PlatformAction::OpenUrl(url) => java(|env, activity| {
                    let url = env.new_string(url)?;
                    env.call_method(activity, jni::jni_str!("openUrl"), jni::jni_sig!("(Ljava/lang/String;)V"), &[JValue::Object(&url)])?;
                    Ok(())
                }),
                PlatformAction::SaveDownload { key, source, name } => java(|env, activity| {
                    let key = env.new_string(key)?;
                    let source = env.new_string(source.to_string_lossy())?;
                    let name = env.new_string(name)?;
                    env.call_method(
                        activity,
                        jni::jni_str!("exportFile"),
                        jni::jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V"),
                        &[JValue::Object(&key), JValue::Object(&source), JValue::Object(&name)],
                    )?;
                    Ok(())
                }),
                PlatformAction::UseDownload(saved, action, target) => {
                    debug_assert!(matches!(action, crate::app::SavedAction::Open));
                    java(|env, activity| {
                        let reference = env.new_string(saved.reference)?;
                        let mime = env.new_string(saved.mime_type)?;
                        let identity = env.new_string(target.identity)?;
                        let lineage = env.new_string(target.lineage)?;
                        let session = env.new_string(target.session)?;
                        let entry = env.new_string(target.entry)?;
                        env.call_method(
                            activity,
                            jni::jni_str!("openSaved"),
                            jni::jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V"),
                            &[
                                JValue::Object(&reference),
                                JValue::Object(&mime),
                                JValue::Object(&identity),
                                JValue::Object(&lineage),
                                JValue::Object(&session),
                                JValue::Object(&entry),
                            ],
                        )?;
                        Ok(())
                    })
                }
            };
            if let (Some(key), Err(error)) = (&save_key, &result) {
                self.app.complete_save(key, Err(error.clone()));
            } else {
                self.app.report(result.map_err(anyhow::Error::msg));
            }
        }
    }
}
impl chad::android::App for Android {
    fn configure(files_dir: &Path) -> Result<(), String> {
        let root = files_dir.join("tau2");
        crate::crash::install(root.clone());
        let _ = DATA_ROOT.set(root);
        Ok(())
    }
    fn init(ctx: &mut Ctx) -> Result<Self, String> {
        let startup = Instant::now();
        log::info!("tau-startup stage=storage-begin");
        let root = DATA_ROOT.get().ok_or("Private storage unavailable")?.clone();
        *RUNTIME.lock().map_err(|_| "Runtime lock poisoned")? = Some(Runtime {
            window: Arc::downgrade(&ctx.window),
            events: vec![],
        });
        let window = Arc::downgrade(&ctx.window);
        let store = Store::open(root)
            .map_err(|e| format!("Open authored local database: {e:#}"))?;
        log::info!("tau-startup stage=storage-ready elapsed_ms={}", startup.elapsed().as_millis());
        let app = App::new(
            ctx,
            store,
            Arc::new(move || {
                if let Some(w) = window.upgrade() {
                    w.request_redraw();
                }
            }),
            true,
        )
        .map_err(|e| format!("Restore client UI: {e:#}"))?;
        log::info!("tau-startup stage=app-ready elapsed_ms={}", startup.elapsed().as_millis());
        let mut android = Self {
            app,
            startup: Some(startup),
            import_scope: None,
            modifiers: ModifiersState::empty(),
            touches: HashSet::new(),
            input: None,
            last_input_key: None,
            last_caret: None,
            input_menu: false,
        };
        android.layout(ctx);
        Ok(android)
    }
    fn event(&mut self, ctx: &mut Ctx, event: &WindowEvent) {
        self.native_events();
        match event {
            WindowEvent::PointerButton {
                state,
                position,
                button: ButtonSource::Touch { finger_id, .. },
                ..
            } => {
                let id = finger_id.into_raw() as u64;
                let point = Vec2::new(position.x as f32, position.y as f32);
                if state.is_pressed() {
                    self.touches.insert(id);
                    self.app.press(id, point, true);
                } else {
                    self.touches.remove(&id);
                    self.app.release(id, point);
                }
            }
            WindowEvent::PointerMoved {
                position,
                source: PointerSource::Touch { finger_id, .. },
                ..
            } => {
                let id = finger_id.into_raw() as u64;
                let point = Vec2::new(position.x as f32, position.y as f32);
                self.app.motion(id, point);
            }
            WindowEvent::PointerLeft { kind: PointerKind::Touch(finger_id), .. } => {
                let id = finger_id.into_raw() as u64;
                // Normal ACTION_UP emits PointerButton(Released) followed by PointerLeft.
                // Only treat PointerLeft as a gesture cancel when the finger was still active (ACTION_CANCEL).
                if self.touches.remove(&id) {
                    self.app.cancel_pointer();
                }
            }
            WindowEvent::Focused(focused) => {
                self.app.ui.window_focused = *focused;
                if !focused {
                    self.touches.clear();
                    self.app.cancel_pointer();
                    let result = self.app.save();
                    self.app.report(result);
                } else {
                    self.app.ui.dirty = true;
                }
            }
            WindowEvent::CloseRequested => {
                self.back_requested(ctx);
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, .. } if event.state.is_pressed() => {
                let control = (self.modifiers.control_key() && !self.modifiers.alt_key()) || self.modifiers.meta_key();
                let shift = self.modifiers.shift_key();
                if matches!(event.logical_key, Key::Named(NamedKey::GoBack | NamedKey::BrowserBack)) {
                    self.back_requested(ctx);
                } else if let Some(key) = crate::keyboard::named(&event.logical_key) {
                    self.app.key(key, control, shift);
                } else if control {
                    if let Some(key) = crate::keyboard::shortcut(event) { self.app.key(key, true, shift); }
                } else if let Some(text) = &event.text && !text.chars().any(char::is_control) {
                    self.app.input(text);
                }
            }
            _ => {}
        }
        self.actions(ctx);
    }
    fn mobile_event(&mut self, ctx: &mut Ctx, event: MobileEvent) {
        if matches!(event, MobileEvent::ViewportChanged(_)) {
            self.layout(ctx);
            ctx.request_redraw();
        }
    }
    fn text_input_request(
        &mut self,
        ctx: &mut Ctx,
        session_id: TextInputSessionId,
        request: TextInputRequest,
    ) -> TextInputResponse {
        let response = self.app.text_input_request(session_id, request);
        ctx.request_redraw();
        response
    }
    fn back_requested(&mut self, ctx: &mut Ctx) -> bool {
        if ctx.mobile_viewport().keyboard_visible {
            ctx.hide_keyboard();
        } else {
            self.app.back();
            self.actions(ctx);
        }
        ctx.request_redraw();
        true
    }
    fn update(&mut self, ctx: &mut Ctx) {
        self.native_events();
        if self.app.tick(ctx.dt) {
            ctx.request_redraw();
        }
        self.actions(ctx);
    }
    fn suspended(&mut self, _: &mut Ctx) {
        self.native_events();
        self.touches.clear();
        self.app.set_connection_visible(false);
        self.app.cancel_pointer();
        let result = self.app.save();
        self.app.report(result);
    }
    fn resumed(&mut self, ctx: &mut Ctx) {
        self.layout(ctx);
        self.app.set_connection_visible(true);
        ctx.request_redraw();
    }
    fn frame(&mut self, ctx: &mut Ctx, view: &wgpu::TextureView) {
        self.app.frame(ctx, view);
        if let Some(startup) = self.startup.take() {
            log::info!("tau-startup stage=first-frame-rendered elapsed_ms={}", startup.elapsed().as_millis());
        }
        self.sync_input(ctx);
        if std::mem::take(&mut self.input_menu) && self.input.is_some() {
            let result = ctx.show_text_menu();
            self.app.report(result.map_err(anyhow::Error::msg));
        }
    }
}

chad::android_activity_entry!(
    Android,
    Config {
        redraw: chad::RedrawMode::OnDemand,
        device_limits: wgpu::Limits {
            max_texture_dimension_2d: 4096,
            ..wgpu::Limits::downlevel_defaults()
        },
        ..Default::default()
    }
);

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_tau_rust_MainActivity_nativeBindActivity(
    mut env: EnvUnowned,
    _: JClass,
    activity: JObject,
) {
    env.with_env(|env| {
        let vm = env.get_java_vm()?;
        let activity = env.new_global_ref(activity)?;
        if let Ok(mut guard) = ACTIVITY.lock() {
            *guard = Some(ActivityBridge { vm, activity });
        }
        Ok::<_, jni::errors::Error>(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_tau_rust_MainActivity_nativeUnbindActivity(
    _: EnvUnowned,
    _: JClass,
) {
    if let Ok(mut guard) = ACTIVITY.lock() {
        *guard = None;
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_tau_rust_MainActivity_nativeResult(
    mut env: EnvUnowned,
    _: JClass,
    kind: jint,
    first: JString,
    second: JString,
) {
    env.with_env(|env| {
        let a = first.try_to_string(env)?;
        let b = second.try_to_string(env)?;
        queue(match kind {
            1 => NativeEvent::File(a.into(), b),
            2 => NativeEvent::Paste(b.parse().unwrap_or(0), a),
            4 => NativeEvent::Saved(a, serde_json::from_str(&b).map_err(|e| e.to_string())),
            5 => NativeEvent::Saved(a, Err(b)),
            6 => match serde_json::from_str::<(String, String, String)>(&b) {
                Ok((lineage, session, entry)) => NativeEvent::Missing(a, lineage, session, entry),
                Err(_) => NativeEvent::Error("Invalid missing-download response".into()),
            },
            _ => NativeEvent::Error(a),
        });
        Ok::<_, jni::errors::Error>(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}
