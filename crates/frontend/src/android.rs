use crate::{
    app::{App, PlatformAction},
    store::Store,
    turn_alerts::{AlertEvent, TurnAlerts},
};
use chad::{
    ChadApp, Config, Ctx, Waker, wgpu,
    android::{MobileViewport, PhysicalRect, TextInputOptions},
    winit::{
        event::{ButtonSource, PointerKind, PointerSource, WindowEvent},
        keyboard::{Key, ModifiersState, NamedKey},
        text_input::{TextInputRequest, TextInputResponse, TextInputSessionId},
    },
};
use jni::{
    EnvUnowned, JavaVM,
    errors::ThrowRuntimeExAndDefault,
    objects::{Global, JClass, JObject, JString, JValue},
    sys::{jboolean, jint},
};
use sanscale::Vec2;
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};

enum NativeEvent {
    File(PathBuf, String),
    Paste(u64, String),
    Saved(String, Result<crate::store::SavedDownload, String>),
    Missing(String, String, String, String),
    OpenSession(String),
    Error(String),
}
struct Runtime {
    waker: Waker,
    events: Vec<NativeEvent>,
}
struct ActivityBridge {
    vm: JavaVM,
    activity: Global<JObject<'static>>,
}
struct ServiceBridge {
    vm: JavaVM,
    app_context: Global<JObject<'static>>,
    service_class: Global<JClass<'static>>,
}
static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);
static ACTIVITY: Mutex<Option<ActivityBridge>> = Mutex::new(None);
static SERVICE: Mutex<Option<ServiceBridge>> = Mutex::new(None);
static ALERTS: Mutex<Option<TurnAlerts>> = Mutex::new(None);
static PENDING_OPEN: Mutex<Option<String>> = Mutex::new(None);

fn queue(event: NativeEvent) {
    if let Ok(mut guard) = RUNTIME.lock()
        && let Some(rt) = guard.as_mut()
    {
        rt.events.push(event);
        rt.waker.wake();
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
fn java_service(
    call: impl for<'local> FnOnce(
        &mut jni::Env<'local>,
        &JObject<'local>,
        &JClass<'local>,
    ) -> jni::errors::Result<()>,
) {
    let Ok(guard) = SERVICE.lock() else { return };
    let Some(bridge) = guard.as_ref() else { return };
    let _ = bridge
        .vm
        .attach_current_thread(|env| call(env, bridge.app_context.as_obj(), &bridge.service_class));
}
fn dispatch_alert(event: AlertEvent) {
    match event {
        AlertEvent::RequestPermission => {
            let _ = java(|env, activity| {
                env.call_method(activity, jni::jni_str!("requestNotificationPermission"), jni::jni_sig!("()V"), &[])?;
                Ok(())
            });
        }
        AlertEvent::Notify { session_id, title, body, is_error } => {
            java_service(|env, ctx, cls| {
                let sid = env.new_string(&session_id)?;
                let title = env.new_string(&title)?;
                let body = env.new_string(&body)?;
                env.call_static_method(
                    cls,
                    jni::jni_str!("postTurnNotification"),
                    jni::jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Z)V"),
                    &[
                        JValue::Object(ctx),
                        JValue::Object(&sid),
                        JValue::Object(&title),
                        JValue::Object(&body),
                        JValue::Bool(is_error),
                    ],
                )?;
                Ok(())
            });
        }
        AlertEvent::Cancel { session_id } => {
            java_service(|env, ctx, cls| {
                let sid = env.new_string(&session_id)?;
                env.call_static_method(
                    cls,
                    jni::jni_str!("cancelTurnNotification"),
                    jni::jni_sig!("(Landroid/content/Context;Ljava/lang/String;)V"),
                    &[JValue::Object(ctx), JValue::Object(&sid)],
                )?;
                Ok(())
            });
        }
        AlertEvent::ServiceActive(count) => {
            java_service(|env, ctx, cls| {
                env.call_static_method(
                    cls,
                    jni::jni_str!("syncService"),
                    jni::jni_sig!("(Landroid/content/Context;IZ)V"),
                    &[
                        JValue::Object(ctx),
                        JValue::Int(count.min(i32::MAX as usize) as i32),
                        JValue::Bool(false),
                    ],
                )?;
                Ok(())
            });
        }
    }
}

struct Android {
    app: App,
    startup: Option<Instant>,
    import_scope: Option<(String, String)>,
    modifiers: ModifiersState,
    touches: HashSet<u64>,
    input: Option<(u64, u64)>,
    connected_input: Option<u64>,
    last_input_key: Option<(u64, u64, TextInputOptions)>,
    last_caret: Option<PhysicalRect>,
    input_menu: Option<Instant>,
}
impl Android {
    fn init_android(ctx: &mut Ctx) -> Result<Self, String> {
        let startup = Instant::now();
        let root = ctx.files_dir().join("tau2");
        crate::crash::install(root.clone());
        log::info!("tau-startup stage=storage-begin");
        let waker = ctx.waker();
        let mut initial_events = vec![];
        if let Ok(mut pending) = PENDING_OPEN.lock()
            && let Some(session_id) = pending.take()
        {
            initial_events.push(NativeEvent::OpenSession(session_id));
        }
        *RUNTIME.lock().map_err(|_| "Runtime lock poisoned")? = Some(Runtime {
            waker: waker.clone(),
            events: initial_events,
        });
        let store = Store::open(root)
            .map_err(|e| format!("Open authored local database: {e:#}"))?;
        log::info!("tau-startup stage=storage-ready elapsed_ms={}", startup.elapsed().as_millis());
        let app = App::new(ctx, store, Arc::new(move || waker.wake()), true)
            .map_err(|e| format!("Restore client UI: {e:#}"))?;
        app.controller.turn_alerts.set_sink(dispatch_alert);
        if let Ok(mut alerts) = ALERTS.lock() {
            *alerts = Some(app.controller.turn_alerts.clone());
        }
        log::info!("tau-startup stage=app-ready elapsed_ms={}", startup.elapsed().as_millis());
        let mut android = Self {
            app,
            startup: Some(startup),
            import_scope: None,
            modifiers: ModifiersState::empty(),
            touches: HashSet::new(),
            input: None,
            connected_input: None,
            last_input_key: None,
            last_caret: None,
            input_menu: None,
        };
        android.layout(ctx);
        Ok(android)
    }
    fn sync_input(&mut self, ctx: &mut Ctx) {
        let (next, result) = match self.app.native_input() {
            Some((mut input, request)) => {
                let next = Some((input.id, request));
                let show = self.input != next;
                let key = (input.id, input.revision, input.options);
                let caret_needed = show || self.input_menu.is_some() || self.last_input_key != Some(key)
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
            Ok(()) => {
                if next.map(|(id, _)| id) != self.input.map(|(id, _)| id) {
                    self.connected_input = None;
                }
                self.input = next;
            }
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
                NativeEvent::OpenSession(session_id) => self.app.open_session(&session_id),
                NativeEvent::Error(error) => self.app.report(Err(anyhow::anyhow!(error))),
            }
        }
    }
    fn actions(&mut self, ctx: &mut Ctx) {
        for action in self.app.actions() {
            let save_key = match &action { PlatformAction::SaveDownload { key, .. } => Some(key.clone()), _ => None };
            let result = match action {
                PlatformAction::InputMenu => { self.input_menu = Some(Instant::now()); Ok(()) }
                PlatformAction::Haptic => { ctx.selection_haptic(); Ok(()) }
                PlatformAction::Background => { ctx.move_task_to_back(); Ok(()) }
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
impl ChadApp for Android {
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
                if matches!(event.logical_key, Key::Named(NamedKey::GoBack | NamedKey::BrowserBack)) {
                    self.back_requested(ctx);
                } else {
                    crate::keyboard::dispatch(event, self.modifiers, &mut self.app, false);
                }
            }
            _ => {}
        }
        self.actions(ctx);
        if self.app.needs_redraw() {
            ctx.request_redraw();
        }
    }
    fn viewport_changed(&mut self, ctx: &mut Ctx, _viewport: MobileViewport) {
        self.layout(ctx);
        ctx.request_redraw();
    }
    fn text_input_request(
        &mut self,
        ctx: &mut Ctx,
        session_id: TextInputSessionId,
        request: TextInputRequest,
    ) -> TextInputResponse {
        self.connected_input = Some(session_id.into_raw());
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
        if let Some(requested_at) = self.input_menu {
            if let Some((id, _)) = self.input {
                if self.connected_input == Some(id) || requested_at.elapsed() >= std::time::Duration::from_millis(250) {
                    self.input_menu = None;
                    let result = ctx.show_text_menu();
                    self.app.report(result.map_err(anyhow::Error::msg));
                } else {
                    ctx.request_redraw();
                }
            } else {
                self.input_menu = None;
            }
        }
        if self.app.needs_redraw() {
            ctx.request_redraw();
        }
    }
}

chad::android_entry!(
    Android,
    Config {
        redraw: chad::RedrawMode::OnDemand,
        device_limits: wgpu::Limits {
            max_texture_dimension_2d: 4096,
            ..wgpu::Limits::downlevel_defaults()
        },
        ..Default::default()
    },
    Android::init_android
);

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_tau_rust_MainActivity_nativeBindActivity(
    mut env: EnvUnowned,
    _: JClass,
    activity: JObject,
    app_context: JObject,
    service_class: JClass,
) {
    env.with_env(|env| {
        let vm = env.get_java_vm()?;
        let activity = env.new_global_ref(activity)?;
        let app_context = env.new_global_ref(app_context)?;
        let service_class = env.new_global_ref(service_class)?;
        if let Ok(mut guard) = SERVICE.lock() {
            *guard = Some(ServiceBridge { vm: env.get_java_vm()?, app_context, service_class });
        }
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
pub extern "system" fn Java_app_tau_rust_MainActivity_nativeLifecycle(
    _: EnvUnowned,
    _: JClass,
    foreground: jboolean,
) -> jint {
    let alerts = ALERTS.lock().ok().and_then(|g| g.clone());
    match alerts {
        Some(alerts) => alerts.set_foreground(foreground).min(i32::MAX as usize) as jint,
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_tau_rust_MainActivity_nativeOpenSession(
    mut env: EnvUnowned,
    _: JClass,
    session_id: JString,
) {
    env.with_env(|env| {
        let id = session_id.try_to_string(env)?;
        if let Ok(mut guard) = RUNTIME.lock()
            && let Some(rt) = guard.as_mut()
        {
            rt.events.push(NativeEvent::OpenSession(id));
            rt.waker.wake();
        } else if let Ok(mut pending) = PENDING_OPEN.lock() {
            *pending = Some(id);
        }
        Ok::<_, jni::errors::Error>(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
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
