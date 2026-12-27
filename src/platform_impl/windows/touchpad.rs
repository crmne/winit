//! Native Windows Precision Touchpad input for a single window.
//!
//! This module opts in only when the full Windows 11 pointer-history and
//! Interaction Context path is available. That leaves the ordinary wheel path
//! intact on older Windows versions and systems with missing entry points.
//! The implementation builds on Microsoft's Precision Touchpad sample and
//! rust-windowing/winit#4732 and #4859.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::marker::PhantomData;
use std::panic::AssertUnwindSafe;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use windows_sys::Win32::Foundation::{BOOL, HMODULE, HWND};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleW, GetProcAddress, LoadLibraryExW,
    LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::UI::Controls::{POINTER_TYPE_INFO, POINTER_TYPE_INFO_0};
use windows_sys::Win32::UI::Input::Pointer::{
    POINTER_FLAG_CANCELED, POINTER_FLAG_INCONTACT, POINTER_FLAG_UP, POINTER_TOUCH_INFO,
};
use windows_sys::Win32::UI::Input::{IMDT_MOUSE, IMDT_TOUCHPAD, INPUT_MESSAGE_SOURCE};
use windows_sys::Win32::UI::InteractionContext::{
    HINTERACTIONCONTEXT, INTERACTION_CONFIGURATION_FLAG_MANIPULATION,
    INTERACTION_CONFIGURATION_FLAG_MANIPULATION_RAILS_X,
    INTERACTION_CONFIGURATION_FLAG_MANIPULATION_RAILS_Y,
    INTERACTION_CONFIGURATION_FLAG_MANIPULATION_SCALING,
    INTERACTION_CONFIGURATION_FLAG_MANIPULATION_TRANSLATION_INERTIA,
    INTERACTION_CONFIGURATION_FLAG_MANIPULATION_TRANSLATION_X,
    INTERACTION_CONFIGURATION_FLAG_MANIPULATION_TRANSLATION_Y, INTERACTION_CONTEXT_CONFIGURATION,
    INTERACTION_CONTEXT_OUTPUT, INTERACTION_CONTEXT_OUTPUT_CALLBACK, INTERACTION_CONTEXT_PROPERTY,
    INTERACTION_CONTEXT_PROPERTY_FILTER_POINTERS, INTERACTION_CONTEXT_PROPERTY_MEASUREMENT_UNITS,
    INTERACTION_FLAG_BEGIN, INTERACTION_FLAG_CANCEL, INTERACTION_FLAG_END,
    INTERACTION_FLAG_INERTIA, INTERACTION_ID_MANIPULATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    KillTimer, PostMessageW, RegisterWindowMessageW, SetTimer, PT_TOUCHPAD,
    WM_POINTERCAPTURECHANGED, WM_POINTERDOWN, WM_POINTERUP, WM_POINTERUPDATE,
};

use crate::dpi::PhysicalPosition;
use crate::event::{DeviceId, MouseScrollDelta, ScrollSource, TouchPhase, WindowEvent};

const USER32_DLL: &[u16] = &[
    b'u' as u16,
    b's' as u16,
    b'e' as u16,
    b'r' as u16,
    b'3' as u16,
    b'2' as u16,
    b'.' as u16,
    b'd' as u16,
    b'l' as u16,
    b'l' as u16,
    0,
];
const NINPUT_DLL: &[u16] = &[
    b'n' as u16,
    b'i' as u16,
    b'n' as u16,
    b'p' as u16,
    b'u' as u16,
    b't' as u16,
    b'.' as u16,
    b'd' as u16,
    b'l' as u16,
    b'l' as u16,
    0,
];

const POINTER_FRAME_HISTORY_ORDINAL: usize = 2694;
const REGISTER_TOUCHPAD_WINDOW_ORDINAL: usize = 2689;
const REGISTER_TOUCHPAD_THREAD_ORDINAL: usize = 2688;
const PROCESS_POINTER_FRAMES2_ORDINAL: usize = 2507;
const REPORT_WINDOW_CONTENT_INERTIA_ORDINAL: usize = 2695;
// These WM_* values are present in Winuser.h but not in windows-sys 0.52.
const WM_STOPINERTIA: u32 = 0x023b;
const WM_ENDINERTIA: u32 = 0x023c;
const INERTIA_TIMER_INTERVAL_MS: u32 = 15;
const MAX_POINTER_INFO_COUNT: usize = 16_384;
const WINDOWS_PATH_BUFFER_LEN: usize = 32_768;

static NEXT_INERTIA_TIMER_ID: AtomicUsize = AtomicUsize::new(1);
static NATIVE_INPUT_LOGGED: OnceLock<()> = OnceLock::new();

thread_local! {
    static INERTIA_TIMER_WINDOWS: RefCell<HashMap<usize, HWND>> = RefCell::new(HashMap::new());
}

fn next_inertia_timer_id() -> usize {
    loop {
        let id = NEXT_INERTIA_TIMER_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

pub(super) fn inertia_timer_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    *MESSAGE.get_or_init(|| {
        let name = "winit.windows.precision-touchpad-inertia.v1"
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        unsafe { RegisterWindowMessageW(name.as_ptr()) }
    })
}

/// Routes a private event-loop timer tick to the window that owns its
/// Interaction Context. The registered message avoids consuming an
/// application-defined WM_TIMER from the public window.
pub(super) fn route_inertia_timer(timer_id: usize) {
    let window =
        INERTIA_TIMER_WINDOWS.with(|windows| windows.try_borrow().ok()?.get(&timer_id).copied());
    let Some(window) = window else {
        return;
    };

    let message = inertia_timer_message();
    if message != 0 {
        unsafe { PostMessageW(window, message, timer_id, 0) };
    }
}

type RegisterTouchpadCapableWindow = unsafe extern "system" fn(HWND, BOOL) -> BOOL;
type RegisterTouchpadCapableThread = unsafe extern "system" fn(BOOL) -> BOOL;
type GetCurrentInputMessageSource = unsafe extern "system" fn(*mut INPUT_MESSAGE_SOURCE) -> BOOL;
type GetPointerType = unsafe extern "system" fn(u32, *mut i32) -> BOOL;
type GetPointerFrameTouchpadInfoHistory =
    unsafe extern "system" fn(u32, *mut u32, *mut u32, *mut POINTER_TOUCH_INFO) -> BOOL;
type ProcessPointerFramesInteractionContext2 =
    unsafe extern "system" fn(HINTERACTIONCONTEXT, u32, u32, *const POINTER_TYPE_INFO) -> i32;
type ReportWindowContentInertia = unsafe extern "system" fn(HWND, BOOL) -> BOOL;
type CreateInteractionContext = unsafe extern "system" fn(*mut HINTERACTIONCONTEXT) -> i32;
type DestroyInteractionContext = unsafe extern "system" fn(HINTERACTIONCONTEXT) -> i32;
type SetInteractionConfiguration = unsafe extern "system" fn(
    HINTERACTIONCONTEXT,
    u32,
    *const INTERACTION_CONTEXT_CONFIGURATION,
) -> i32;
type SetPropertyInteractionContext =
    unsafe extern "system" fn(HINTERACTIONCONTEXT, INTERACTION_CONTEXT_PROPERTY, u32) -> i32;
type RegisterOutputCallbackInteractionContext = unsafe extern "system" fn(
    HINTERACTIONCONTEXT,
    INTERACTION_CONTEXT_OUTPUT_CALLBACK,
    *const c_void,
) -> i32;
type ProcessInertiaInteractionContext = unsafe extern "system" fn(HINTERACTIONCONTEXT) -> i32;
type StopInteractionContext = unsafe extern "system" fn(HINTERACTIONCONTEXT) -> i32;

#[derive(Clone, Copy)]
struct InteractionFunctions {
    create: CreateInteractionContext,
    destroy: DestroyInteractionContext,
    set_configuration: SetInteractionConfiguration,
    set_property: SetPropertyInteractionContext,
    register_callback: RegisterOutputCallbackInteractionContext,
    process_pointer_frames: ProcessPointerFramesInteractionContext2,
    process_inertia: ProcessInertiaInteractionContext,
    stop: StopInteractionContext,
    report_inertia: ReportWindowContentInertia,
}

/// Touchpad input state for one native window.
///
/// The state is deliberately tied to its creating thread because Windows sends
/// pointer and timer messages to the owning event-loop thread.
pub(super) struct Touchpad {
    hwnd: HWND,
    register_window: Option<RegisterTouchpadCapableWindow>,
    register_thread: Option<RegisterTouchpadCapableThread>,
    get_pointer_type: Option<GetPointerType>,
    get_pointer_frame_history: Option<GetPointerFrameTouchpadInfoHistory>,
    skip_pointer_frame_messages: Option<super::util::SkipPointerFrameMessages>,
    interaction: Option<InteractionFunctions>,
    context: HINTERACTIONCONTEXT,
    output: Arc<Mutex<InteractionOutput>>,
    fingers: FingerScrollState,
    suppressed_primary_click: SuppressedPrimaryClick,
    registered: bool,
    _thread_bound: PhantomData<Rc<()>>,
}

#[derive(Default)]
struct SuppressedPrimaryClick {
    release: bool,
}

impl SuppressedPrimaryClick {
    fn press(&mut self, suppress: bool) -> bool {
        // A new press replaces stale state from a release that Windows did not
        // deliver, so it cannot consume a later, unrelated release.
        self.release = suppress;
        suppress
    }

    fn take_release(&mut self) -> bool {
        std::mem::take(&mut self.release)
    }
}

pub(super) enum PointerMessageResult {
    NotTouchpad,
    ForwardToDefWindowProc,
    Handled(Vec<WindowEvent>),
}

impl Touchpad {
    /// Registers `hwnd` when the full native path is available. Otherwise it
    /// returns an inert value so the caller can keep normal wheel handling.
    pub(super) fn new(hwnd: HWND, timer_target_hwnd: HWND) -> Self {
        let get_pointer_type = get_pointer_type_lookup();
        let touchpad = Self::try_new(hwnd, timer_target_hwnd, get_pointer_type);
        if NATIVE_INPUT_LOGGED.set(()).is_ok() {
            tracing::info!(
                native_input_enabled = touchpad.is_some(),
                "Windows native Precision Touchpad input"
            );
        }
        touchpad.unwrap_or_else(|| Self::disabled(hwnd, timer_target_hwnd, get_pointer_type))
    }

    fn try_new(
        hwnd: HWND,
        timer_target_hwnd: HWND,
        get_pointer_type: Option<GetPointerType>,
    ) -> Option<Self> {
        if hwnd == 0 || timer_target_hwnd == 0 {
            return None;
        }

        let register_window = register_touchpad_window_lookup()?;
        let register_thread = register_touchpad_thread_lookup()?;
        let get_pointer_type = get_pointer_type?;
        let get_pointer_frame_history = pointer_frame_history_lookup()?;
        let skip_pointer_frame_messages = (*super::util::SKIP_POINTER_FRAME_MESSAGES)?;
        let interaction = interaction_functions_lookup()?;

        let output = Arc::new(Mutex::new(InteractionOutput {
            hwnd,
            timer_target_hwnd,
            report_inertia: Some(interaction.report_inertia),
            ..Default::default()
        }));
        let mut context = 0;
        if unsafe { (interaction.create)(&mut context) } < 0 || context == 0 {
            if context != 0 {
                unsafe {
                    let _ = (interaction.destroy)(context);
                }
            }
            return None;
        }

        let configuration = INTERACTION_CONTEXT_CONFIGURATION {
            interactionId: INTERACTION_ID_MANIPULATION,
            enable: INTERACTION_CONFIGURATION_FLAG_MANIPULATION
                | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_TRANSLATION_X
                | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_TRANSLATION_Y
                | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_SCALING
                | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_TRANSLATION_INERTIA
                | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_RAILS_X
                | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_RAILS_Y,
        };
        let configured = unsafe {
            (interaction.set_configuration)(context, 1, &configuration) >= 0
                && (interaction.set_property)(
                    context,
                    INTERACTION_CONTEXT_PROPERTY_MEASUREMENT_UNITS,
                    1, // Screen units, which match Winit's physical-pixel deltas.
                ) >= 0
                && (interaction.set_property)(
                    context,
                    INTERACTION_CONTEXT_PROPERTY_FILTER_POINTERS,
                    0,
                ) >= 0
                && (interaction.register_callback)(
                    context,
                    Some(interaction_output_callback),
                    Arc::as_ptr(&output).cast(),
                ) >= 0
        };
        if !configured {
            unsafe {
                let _ = (interaction.destroy)(context);
            }
            return None;
        }

        // Register only after every optional history and interaction entry
        // point has been resolved and the context is ready. Thread registration
        // is needed for GetCurrentInputMessageSource to identify touchpad input.
        if unsafe { register_thread(1) } == 0 {
            unsafe {
                let _ = (interaction.stop)(context);
                let _ = (interaction.destroy)(context);
            }
            return None;
        }
        if unsafe { register_window(hwnd, 1) } == 0 {
            unsafe {
                let _ = register_thread(0);
                let _ = (interaction.stop)(context);
                let _ = (interaction.destroy)(context);
            }
            return None;
        }

        Some(Self {
            hwnd,
            register_window: Some(register_window),
            register_thread: Some(register_thread),
            get_pointer_type: Some(get_pointer_type),
            get_pointer_frame_history: Some(get_pointer_frame_history),
            skip_pointer_frame_messages: Some(skip_pointer_frame_messages),
            interaction: Some(interaction),
            context,
            output,
            fingers: FingerScrollState::default(),
            suppressed_primary_click: SuppressedPrimaryClick::default(),
            registered: true,
            _thread_bound: PhantomData,
        })
    }

    fn disabled(
        hwnd: HWND,
        timer_target_hwnd: HWND,
        get_pointer_type: Option<GetPointerType>,
    ) -> Self {
        Self {
            hwnd,
            register_window: None,
            register_thread: None,
            get_pointer_type,
            get_pointer_frame_history: None,
            skip_pointer_frame_messages: None,
            interaction: None,
            context: 0,
            output: Arc::new(Mutex::new(InteractionOutput {
                hwnd,
                timer_target_hwnd,
                ..Default::default()
            })),
            fingers: FingerScrollState::default(),
            suppressed_primary_click: SuppressedPrimaryClick::default(),
            registered: false,
            _thread_bound: PhantomData,
        }
    }

    /// Handles a touchpad pointer message. `None` means it was not a
    /// touchpad message and should continue through Winit's normal pointer
    /// handling. `Some(empty)` means a touchpad frame was handled without a
    /// scroll event.
    pub(super) fn handle_pointer_message(
        &mut self,
        hwnd: HWND,
        message: u32,
        wparam: usize,
    ) -> PointerMessageResult {
        if hwnd != self.hwnd
            || !matches!(
                message,
                WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP | WM_POINTERCAPTURECHANGED
            )
        {
            return PointerMessageResult::NotTouchpad;
        }

        let pointer_id = (wparam as u32) & 0xffff;
        let known_touchpad_pointer = self.fingers.active_pointers.contains(&pointer_id);
        let is_touchpad = known_touchpad_pointer
            || self.get_pointer_type.is_some_and(|get_pointer_type| {
                let mut pointer_type = 0;
                (unsafe { get_pointer_type(pointer_id, &mut pointer_type) }) != 0
                    && pointer_type == PT_TOUCHPAD
            });
        if !is_touchpad {
            return PointerMessageResult::NotTouchpad;
        }

        if message == WM_POINTERCAPTURECHANGED {
            return PointerMessageResult::Handled(self.cancel_pointer_frame(pointer_id));
        }

        let (Some(get_pointer_frame_history), Some(interaction)) =
            (self.get_pointer_frame_history, self.interaction)
        else {
            return PointerMessageResult::ForwardToDefWindowProc;
        };

        let mut frame_count = 0;
        let mut pointer_count = 0;
        if unsafe {
            get_pointer_frame_history(
                pointer_id,
                &mut frame_count,
                &mut pointer_count,
                std::ptr::null_mut(),
            )
        } == 0
            || frame_count == 0
            || pointer_count == 0
        {
            return PointerMessageResult::Handled(self.cancel_pointer_frame(pointer_id));
        }

        let Some(info_count) = (frame_count as usize).checked_mul(pointer_count as usize) else {
            return PointerMessageResult::Handled(self.cancel_pointer_frame(pointer_id));
        };
        if info_count > MAX_POINTER_INFO_COUNT {
            return PointerMessageResult::Handled(self.cancel_pointer_frame(pointer_id));
        }

        let mut touch_infos: Vec<POINTER_TOUCH_INFO> =
            vec![unsafe { std::mem::zeroed() }; info_count];
        let mut actual_frame_count = frame_count;
        let mut actual_pointer_count = pointer_count;
        if unsafe {
            get_pointer_frame_history(
                pointer_id,
                &mut actual_frame_count,
                &mut actual_pointer_count,
                touch_infos.as_mut_ptr(),
            )
        } == 0
        {
            return PointerMessageResult::Handled(self.cancel_pointer_frame(pointer_id));
        }
        let actual_info_count =
            (actual_frame_count as usize).checked_mul(actual_pointer_count as usize);
        let Some(actual_info_count) = actual_info_count else {
            return PointerMessageResult::Handled(self.cancel_pointer_frame(pointer_id));
        };
        if actual_info_count != touch_infos.len() || actual_pointer_count == 0 {
            return PointerMessageResult::Handled(self.cancel_pointer_frame(pointer_id));
        }

        // The history includes frames that remain queued as individual pointer
        // messages. Remove them so we do not replay already processed movement.
        self.skip_pointer_frame_messages(pointer_id);

        let mut events = Vec::new();
        if message == WM_POINTERDOWN {
            self.cancel_momentum();
            events.extend(self.take_interaction_events());
        }

        // Windows returns coalesced history newest-first. Update contact state
        // chronologically; Interaction Context produces the native screen-space
        // manipulation deltas and suppresses the disambiguation jump.
        let mut contact_cancelled = false;
        for frame in touch_infos.chunks_exact(actual_pointer_count as usize).rev() {
            contact_cancelled |= self.fingers.update_frame(frame);
        }

        let pointer_infos = touch_infos
            .into_iter()
            .map(|touch_info| POINTER_TYPE_INFO {
                r#type: touch_info.pointerInfo.pointerType,
                Anonymous: POINTER_TYPE_INFO_0 { touchInfo: touch_info },
            })
            .collect::<Vec<_>>();
        let result = unsafe {
            (interaction.process_pointer_frames)(
                self.context,
                actual_frame_count,
                actual_pointer_count,
                pointer_infos.as_ptr(),
            )
        };
        if result < 0 || contact_cancelled {
            events.extend(self.cancel_input());
        }
        events.extend(self.take_interaction_events());

        PointerMessageResult::Handled(events)
    }

    /// Processes one timer message if it belongs to this window's inertia
    /// timer. Other timer messages return `None` for normal dispatch.
    pub(super) fn handle_timer(&mut self, wparam: usize) -> Option<Vec<WindowEvent>> {
        let interaction = self.interaction?;
        if self.context == 0 {
            return None;
        }
        let timer_matches =
            self.with_output(|output| output.inertia_timer != 0 && wparam == output.inertia_timer);
        if !timer_matches {
            return None;
        }

        let result = unsafe { (interaction.process_inertia)(self.context) };
        if result < 0 {
            self.with_output(|output| {
                if output.momentum_active {
                    output.push_momentum(PhysicalPosition::new(0.0, 0.0), TouchPhase::Ended);
                    output.momentum_active = false;
                }
                output.stop_inertia_reporting();
            });
        }
        Some(self.take_interaction_events())
    }

    /// Stops native scroll motion when Windows says the user interrupted
    /// content inertia with a touchpad action.
    pub(super) fn handle_inertia_message(&mut self, message: u32) -> Option<Vec<WindowEvent>> {
        if !self.registered {
            return None;
        }
        match message {
            WM_STOPINERTIA | WM_ENDINERTIA => {
                self.cancel_momentum();
                Some(self.take_interaction_events())
            },
            _ => None,
        }
    }

    /// The most recently observed number of active touchpad contacts.
    pub(super) fn contact_count(&self) -> Option<usize> {
        self.fingers.contact_count
    }

    /// Returns true while two or more touchpad contacts are down, allowing the
    /// window procedure to suppress the synthetic primary click for gestures.
    pub(super) fn should_suppress_primary_click(&mut self) -> bool {
        self.suppressed_primary_click.press(should_suppress_primary_click_for(
            current_input_device_type(),
            self.contact_count(),
        ))
    }

    /// Consumes the release paired with a synthetic primary press that was
    /// suppressed for a multi-contact touchpad gesture.
    pub(super) fn take_suppressed_primary_click_release(&mut self) -> bool {
        self.suppressed_primary_click.take_release()
    }

    /// Stops pending touchpad inertia when wheel input takes over.
    pub(super) fn cancel_for_mouse_wheel(&mut self) -> Vec<WindowEvent> {
        if current_input_device_type() != Some(IMDT_MOUSE) {
            return Vec::new();
        }
        self.cancel_momentum();
        self.take_interaction_events()
    }

    /// Classifies legacy wheel messages, which are still delivered to Winit
    /// for physical mouse wheels after touchpad registration.
    pub(super) fn mouse_wheel_source(&self) -> ScrollSource {
        scroll_source_for_device_type(self.registered, current_input_device_type())
    }

    fn cancel_momentum(&mut self) {
        let had_momentum = self.with_output(|output| {
            let had_momentum = output.momentum_active || output.inertia_timer != 0;
            if output.momentum_active {
                output.push_momentum(PhysicalPosition::new(0.0, 0.0), TouchPhase::Ended);
                output.momentum_active = false;
            }
            output.stop_inertia_reporting();
            had_momentum
        });
        if had_momentum {
            if let Some(interaction) = self.interaction {
                let _ = unsafe { (interaction.stop)(self.context) };
            }
        }
    }

    fn cancel_input(&mut self) -> Vec<WindowEvent> {
        if let Some(interaction) = self.interaction {
            let _ = unsafe { (interaction.stop)(self.context) };
        }
        self.with_output(InteractionOutput::cancel_input);
        self.fingers.cancel();
        self.take_interaction_events()
    }

    fn cancel_pointer_frame(&mut self, pointer_id: u32) -> Vec<WindowEvent> {
        self.skip_pointer_frame_messages(pointer_id);
        self.cancel_input()
    }

    fn skip_pointer_frame_messages(&self, pointer_id: u32) {
        if let Some(skip) = self.skip_pointer_frame_messages {
            unsafe { skip(pointer_id) };
        }
    }

    fn take_interaction_events(&self) -> Vec<WindowEvent> {
        self.with_output(|output| std::mem::take(&mut output.events))
    }

    fn with_output<R>(&self, update: impl FnOnce(&mut InteractionOutput) -> R) -> R {
        let mut output = self.output_lock();
        update(&mut output)
    }

    fn output_lock(&self) -> MutexGuard<'_, InteractionOutput> {
        self.output.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for Touchpad {
    fn drop(&mut self) {
        self.with_output(InteractionOutput::stop_inertia_reporting);
        if let Some(interaction) = self.interaction {
            let _ = unsafe { (interaction.stop)(self.context) };
            let _ = unsafe { (interaction.destroy)(self.context) };
        }
        if self.registered {
            if let Some(register_window) = self.register_window {
                let _ = unsafe { register_window(self.hwnd, 0) };
            }
            if let Some(register_thread) = self.register_thread {
                let _ = unsafe { register_thread(0) };
            }
        }
    }
}

#[derive(Default)]
struct FingerScrollState {
    contact_count: Option<usize>,
    active_pointers: HashSet<u32>,
}

impl FingerScrollState {
    /// Tracks contacts only for click suppression. The coordinate fields in
    /// POINTER_TOUCH_INFO are device-relative and must not drive content motion.
    fn update_frame(&mut self, frame: &[POINTER_TOUCH_INFO]) -> bool {
        let cancelled =
            frame.iter().any(|info| info.pointerInfo.pointerFlags & POINTER_FLAG_CANCELED != 0);
        self.active_pointers = if cancelled {
            HashSet::new()
        } else {
            frame
                .iter()
                .filter(|info| {
                    let flags = info.pointerInfo.pointerFlags;
                    flags & POINTER_FLAG_INCONTACT != 0 && flags & POINTER_FLAG_UP == 0
                })
                .map(|info| info.pointerInfo.pointerId)
                .collect()
        };
        self.contact_count = Some(self.active_pointers.len());
        cancelled
    }

    fn cancel(&mut self) {
        self.contact_count = Some(0);
        self.active_pointers.clear();
    }
}

fn current_input_device_type() -> Option<i32> {
    let get_current_input_message_source = get_current_input_message_source_lookup()?;
    let mut source = INPUT_MESSAGE_SOURCE { deviceType: 0, originId: 0 };
    (unsafe { get_current_input_message_source(&mut source) } != 0).then_some(source.deviceType)
}

fn scroll_source_for_device_type(registered: bool, device_type: Option<i32>) -> ScrollSource {
    if registered && device_type == Some(IMDT_MOUSE) {
        ScrollSource::Wheel
    } else {
        ScrollSource::Unknown
    }
}

fn should_suppress_primary_click_for(
    device_type: Option<i32>,
    contact_count: Option<usize>,
) -> bool {
    device_type == Some(IMDT_TOUCHPAD) && contact_count.is_some_and(|count| count >= 2)
}

fn finger_event(delta: PhysicalPosition<f64>, phase: TouchPhase) -> WindowEvent {
    WindowEvent::MouseWheel {
        device_id: DeviceId::dummy(),
        delta: MouseScrollDelta::PixelDelta(delta),
        phase,
        source: ScrollSource::Finger,
    }
}

fn momentum_event(delta: PhysicalPosition<f64>, phase: TouchPhase) -> WindowEvent {
    WindowEvent::MouseWheel {
        device_id: DeviceId::dummy(),
        delta: MouseScrollDelta::PixelDelta(delta),
        phase,
        source: ScrollSource::Momentum,
    }
}

#[derive(Default)]
struct InteractionOutput {
    hwnd: HWND,
    timer_target_hwnd: HWND,
    report_inertia: Option<ReportWindowContentInertia>,
    events: Vec<WindowEvent>,
    finger_active: bool,
    momentum_active: bool,
    pinch_active: bool,
    inertia_timer: usize,
    inertia_timer_failed: bool,
}

impl InteractionOutput {
    fn on_interaction_output(&mut self, output: &INTERACTION_CONTEXT_OUTPUT) {
        if output.interactionId != INTERACTION_ID_MANIPULATION {
            return;
        }
        let flags = output.interactionFlags;
        let manipulation = unsafe { output.arguments.manipulation };
        let delta = PhysicalPosition::new(
            f64::from(manipulation.delta.translationX),
            f64::from(manipulation.delta.translationY),
        );
        self.on_pinch_output(flags, f64::from(manipulation.delta.scale));
        self.on_manipulation_output(flags, delta);
    }

    fn on_pinch_output(&mut self, flags: u32, scale: f64) {
        if flags & INTERACTION_FLAG_CANCEL != 0 {
            self.end_pinch(TouchPhase::Cancelled);
            return;
        }

        // Interaction Context reports scale as a multiplicative factor. Winit
        // expresses pinch magnification logarithmically, matching macOS and
        // egui-winit's exp(delta) zoom conversion.
        if flags & INTERACTION_FLAG_INERTIA == 0
            && scale.is_finite()
            && scale > 0.0
            && (scale - 1.0).abs() > f64::from(f32::EPSILON)
        {
            self.events.push(WindowEvent::PinchGesture {
                device_id: DeviceId::dummy(),
                delta: scale.ln(),
                phase: if self.pinch_active { TouchPhase::Moved } else { TouchPhase::Started },
            });
            self.pinch_active = true;
        }

        if flags & (INTERACTION_FLAG_INERTIA | INTERACTION_FLAG_END) != 0 {
            self.end_pinch(TouchPhase::Ended);
        }
    }

    fn end_pinch(&mut self, phase: TouchPhase) {
        if self.pinch_active {
            self.events.push(WindowEvent::PinchGesture {
                device_id: DeviceId::dummy(),
                delta: 0.0,
                phase,
            });
            self.pinch_active = false;
        }
    }

    fn on_manipulation_output(&mut self, flags: u32, delta: PhysicalPosition<f64>) {
        if flags & INTERACTION_FLAG_CANCEL != 0 {
            if self.finger_active {
                self.push_finger(PhysicalPosition::new(0.0, 0.0), TouchPhase::Cancelled);
                self.finger_active = false;
            }
            if self.momentum_active {
                self.push_momentum(PhysicalPosition::new(0.0, 0.0), TouchPhase::Cancelled);
                self.momentum_active = false;
            }
            self.end_pinch(TouchPhase::Cancelled);
            self.stop_inertia_reporting();
            return;
        }

        if flags & INTERACTION_FLAG_INERTIA != 0 && !self.inertia_timer_failed {
            if self.finger_active {
                self.push_finger(PhysicalPosition::new(0.0, 0.0), TouchPhase::Ended);
                self.finger_active = false;
            }
            if !self.momentum_active {
                self.push_momentum(PhysicalPosition::new(0.0, 0.0), TouchPhase::Started);
                self.momentum_active = true;
            }
            if valid_delta(delta) {
                self.push_momentum(delta, TouchPhase::Moved);
            }
        } else if flags & INTERACTION_FLAG_INERTIA == 0 {
            if !self.finger_active && (flags & INTERACTION_FLAG_BEGIN != 0 || valid_delta(delta)) {
                self.push_finger(PhysicalPosition::new(0.0, 0.0), TouchPhase::Started);
                self.finger_active = true;
            }
            if self.finger_active && valid_delta(delta) {
                self.push_finger(delta, TouchPhase::Moved);
            }
            if flags & INTERACTION_FLAG_END != 0 && self.finger_active {
                self.push_finger(PhysicalPosition::new(0.0, 0.0), TouchPhase::Ended);
                self.finger_active = false;
            }
        }

        let ended = flags & INTERACTION_FLAG_END != 0
            || (self.inertia_timer != 0 && flags & INTERACTION_FLAG_INERTIA == 0);
        if ended {
            if self.finger_active {
                self.push_finger(PhysicalPosition::new(0.0, 0.0), TouchPhase::Ended);
                self.finger_active = false;
            }
            if self.momentum_active {
                self.push_momentum(PhysicalPosition::new(0.0, 0.0), TouchPhase::Ended);
                self.momentum_active = false;
            }
            self.stop_inertia_reporting();
        }

        // A terminal inertia packet may contain a final sample. Do not start a
        // timer again after processing that terminal packet.
        if flags & INTERACTION_FLAG_INERTIA != 0
            && flags & INTERACTION_FLAG_END == 0
            && self.inertia_timer == 0
            && !self.inertia_timer_failed
        {
            // The timer is installed on Winit's private event-loop window so
            // it cannot replace an application timer on the public window.
            // WM_TIMER carries nIDEvent, so retain and route this exact ID.
            let timer_id = next_inertia_timer_id();
            let timer = if inertia_timer_message() != 0 {
                unsafe {
                    SetTimer(self.timer_target_hwnd, timer_id, INERTIA_TIMER_INTERVAL_MS, None)
                }
            } else {
                0
            };
            if timer == 0 {
                self.inertia_timer_failed = true;
                if self.momentum_active {
                    self.push_momentum(PhysicalPosition::new(0.0, 0.0), TouchPhase::Ended);
                    self.momentum_active = false;
                }
            } else {
                self.inertia_timer = timer_id;
                INERTIA_TIMER_WINDOWS.with(|windows| {
                    windows.borrow_mut().insert(timer_id, self.hwnd);
                });
                if let Some(report_inertia) = self.report_inertia {
                    let _ = unsafe { report_inertia(self.hwnd, 1) };
                }
            }
        }
    }

    fn push_finger(&mut self, delta: PhysicalPosition<f64>, phase: TouchPhase) {
        self.events.push(finger_event(delta, phase));
    }

    fn push_momentum(&mut self, delta: PhysicalPosition<f64>, phase: TouchPhase) {
        self.events.push(momentum_event(delta, phase));
    }

    fn cancel_input(&mut self) {
        if self.finger_active {
            self.push_finger(PhysicalPosition::new(0.0, 0.0), TouchPhase::Cancelled);
            self.finger_active = false;
        }
        if self.momentum_active {
            self.push_momentum(PhysicalPosition::new(0.0, 0.0), TouchPhase::Cancelled);
            self.momentum_active = false;
        }
        self.end_pinch(TouchPhase::Cancelled);
        self.stop_inertia_reporting();
    }

    fn stop_inertia_reporting(&mut self) {
        if self.inertia_timer != 0 {
            INERTIA_TIMER_WINDOWS.with(|windows| {
                windows.borrow_mut().remove(&self.inertia_timer);
            });
            unsafe {
                let _ = KillTimer(self.timer_target_hwnd, self.inertia_timer);
                if let Some(report_inertia) = self.report_inertia {
                    let _ = report_inertia(self.hwnd, 0);
                }
            }
            self.inertia_timer = 0;
        }
        self.inertia_timer_failed = false;
    }
}

fn valid_delta(delta: PhysicalPosition<f64>) -> bool {
    delta.x.is_finite() && delta.y.is_finite() && (delta.x != 0.0 || delta.y != 0.0)
}

unsafe extern "system" fn interaction_output_callback(
    client_data: *const c_void,
    output: *const INTERACTION_CONTEXT_OUTPUT,
) {
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
        if client_data.is_null() || output.is_null() {
            return;
        }
        let output_state = unsafe { &*(client_data as *const Mutex<InteractionOutput>) };
        let mut output_state =
            output_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        output_state.on_interaction_output(unsafe { &*output });
    }));
}

fn user32_module() -> Option<HMODULE> {
    let module = unsafe { GetModuleHandleW(USER32_DLL.as_ptr()) };
    (module != 0).then_some(module)
}

fn ninput_module() -> Option<HMODULE> {
    static NINPUT: OnceLock<usize> = OnceLock::new();
    // Use the absolute System32 path so a same-named DLL from the current
    // directory or another application-controlled search location cannot be
    // loaded. The module remains mapped for the process lifetime so the cached
    // optional function pointers stay valid.
    let address = *NINPUT.get_or_init(|| {
        let mut system_directory = vec![0; WINDOWS_PATH_BUFFER_LEN];
        let system_directory_len = unsafe {
            GetSystemDirectoryW(system_directory.as_mut_ptr(), system_directory.len() as u32)
        } as usize;
        if system_directory_len == 0 || system_directory_len >= system_directory.len() {
            return 0;
        }

        let mut expected_path = system_directory[..system_directory_len].to_vec();
        if !matches!(expected_path.last(), Some(value) if *value == b'\\' as u16 || *value == b'/' as u16)
        {
            expected_path.push(b'\\' as u16);
        }
        expected_path.extend_from_slice(NINPUT_DLL);

        let module = unsafe {
            LoadLibraryExW(expected_path.as_ptr(), 0, LOAD_LIBRARY_SEARCH_SYSTEM32)
        };
        if module == 0 {
            return 0;
        }

        // Verify what the loader returned as well as constraining its search.
        // This rejects a same-basename module already present in the process
        // if the loader resolves the request to that existing mapping.
        let mut loaded_path = vec![0; WINDOWS_PATH_BUFFER_LEN];
        let loaded_path_len = unsafe {
            GetModuleFileNameW(module, loaded_path.as_mut_ptr(), loaded_path.len() as u32)
        } as usize;
        let expected_path = &expected_path[..expected_path.len() - 1];
        if loaded_path_len == 0
            || loaded_path_len >= loaded_path.len()
            || !wide_paths_equal_ignore_ascii_case(
                &loaded_path[..loaded_path_len],
                expected_path,
            )
        {
            return 0;
        }

        module as usize
    });
    (address != 0).then_some(address as HMODULE)
}

fn wide_paths_equal_ignore_ascii_case(left: &[u16], right: &[u16]) -> bool {
    fn fold_ascii_case(value: u16) -> u16 {
        if (b'A' as u16..=b'Z' as u16).contains(&value) {
            value + (b'a' - b'A') as u16
        } else {
            value
        }
    }

    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| fold_ascii_case(*left) == fold_ascii_case(*right))
}

type UntypedProc = unsafe extern "system" fn() -> isize;

fn user32_proc(name_or_ordinal: *const u8) -> Option<UntypedProc> {
    let module = user32_module()?;
    unsafe { GetProcAddress(module, name_or_ordinal) }
}

fn ninput_proc(name_or_ordinal: *const u8) -> Option<UntypedProc> {
    let module = ninput_module()?;
    unsafe { GetProcAddress(module, name_or_ordinal) }
}

fn register_touchpad_window_lookup() -> Option<RegisterTouchpadCapableWindow> {
    static REGISTER: OnceLock<Option<RegisterTouchpadCapableWindow>> = OnceLock::new();
    *REGISTER.get_or_init(|| {
        let address = user32_proc(REGISTER_TOUCHPAD_WINDOW_ORDINAL as *const u8)?;
        Some(unsafe { std::mem::transmute::<UntypedProc, RegisterTouchpadCapableWindow>(address) })
    })
}

fn register_touchpad_thread_lookup() -> Option<RegisterTouchpadCapableThread> {
    static REGISTER: OnceLock<Option<RegisterTouchpadCapableThread>> = OnceLock::new();
    *REGISTER.get_or_init(|| {
        let address = user32_proc(REGISTER_TOUCHPAD_THREAD_ORDINAL as *const u8)?;
        Some(unsafe { std::mem::transmute::<UntypedProc, RegisterTouchpadCapableThread>(address) })
    })
}

fn get_current_input_message_source_lookup() -> Option<GetCurrentInputMessageSource> {
    static GET_SOURCE: OnceLock<Option<GetCurrentInputMessageSource>> = OnceLock::new();
    *GET_SOURCE.get_or_init(|| {
        let address = user32_proc(b"GetCurrentInputMessageSource\0".as_ptr())?;
        Some(unsafe { std::mem::transmute::<UntypedProc, GetCurrentInputMessageSource>(address) })
    })
}

fn get_pointer_type_lookup() -> Option<GetPointerType> {
    static GET_POINTER_TYPE: OnceLock<Option<GetPointerType>> = OnceLock::new();
    *GET_POINTER_TYPE.get_or_init(|| {
        let address = user32_proc(b"GetPointerType\0".as_ptr())?;
        Some(unsafe { std::mem::transmute::<UntypedProc, GetPointerType>(address) })
    })
}

fn pointer_frame_history_lookup() -> Option<GetPointerFrameTouchpadInfoHistory> {
    static GET_HISTORY: OnceLock<Option<GetPointerFrameTouchpadInfoHistory>> = OnceLock::new();
    *GET_HISTORY.get_or_init(|| {
        let address = user32_proc(POINTER_FRAME_HISTORY_ORDINAL as *const u8)?;
        Some(unsafe {
            std::mem::transmute::<UntypedProc, GetPointerFrameTouchpadInfoHistory>(address)
        })
    })
}

fn interaction_functions_lookup() -> Option<InteractionFunctions> {
    let create = ninput_proc(b"CreateInteractionContext\0".as_ptr())?;
    let destroy = ninput_proc(b"DestroyInteractionContext\0".as_ptr())?;
    let set_configuration =
        ninput_proc(b"SetInteractionConfigurationInteractionContext\0".as_ptr())?;
    let set_property = ninput_proc(b"SetPropertyInteractionContext\0".as_ptr())?;
    let register_callback = ninput_proc(b"RegisterOutputCallbackInteractionContext\0".as_ptr())?;
    let process_pointer_frames = ninput_proc(PROCESS_POINTER_FRAMES2_ORDINAL as *const u8)?;
    let process_inertia = ninput_proc(b"ProcessInertiaInteractionContext\0".as_ptr())?;
    let stop = ninput_proc(b"StopInteractionContext\0".as_ptr())?;
    let report_inertia = user32_proc(REPORT_WINDOW_CONTENT_INERTIA_ORDINAL as *const u8)?;

    Some(unsafe {
        InteractionFunctions {
            create: std::mem::transmute::<UntypedProc, CreateInteractionContext>(create),
            destroy: std::mem::transmute::<UntypedProc, DestroyInteractionContext>(destroy),
            set_configuration: std::mem::transmute::<UntypedProc, SetInteractionConfiguration>(
                set_configuration,
            ),
            set_property: std::mem::transmute::<UntypedProc, SetPropertyInteractionContext>(
                set_property,
            ),
            register_callback: std::mem::transmute::<
                UntypedProc,
                RegisterOutputCallbackInteractionContext,
            >(register_callback),
            process_pointer_frames: std::mem::transmute::<
                UntypedProc,
                ProcessPointerFramesInteractionContext2,
            >(process_pointer_frames),
            process_inertia: std::mem::transmute::<UntypedProc, ProcessInertiaInteractionContext>(
                process_inertia,
            ),
            stop: std::mem::transmute::<UntypedProc, StopInteractionContext>(stop),
            report_inertia: std::mem::transmute::<UntypedProc, ReportWindowContentInertia>(
                report_inertia,
            ),
        }
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{
        inertia_timer_message, next_inertia_timer_id, scroll_source_for_device_type,
        should_suppress_primary_click_for, wide_paths_equal_ignore_ascii_case, FingerScrollState,
        InteractionOutput, PhysicalPosition, SuppressedPrimaryClick, TouchPhase,
    };

    #[test]
    fn inertia_timer_message_is_registered_and_stable() {
        let message = inertia_timer_message();
        assert_ne!(message, 0);
        assert_eq!(inertia_timer_message(), message);
    }

    #[test]
    fn inertia_timer_ids_are_nonzero_and_unique() {
        let first = next_inertia_timer_id();
        let second = next_inertia_timer_id();

        assert_ne!(first, 0);
        assert_ne!(second, 0);
        assert_ne!(first, second);
    }

    fn pointer_info(flags: u32) -> super::POINTER_TOUCH_INFO {
        let mut info: super::POINTER_TOUCH_INFO = unsafe { std::mem::zeroed() };
        info.pointerInfo.pointerFlags = flags;
        info
    }

    #[test]
    fn direct_manipulation_keeps_screen_delta_and_final_move_before_end() {
        let mut output = InteractionOutput::default();
        output
            .on_manipulation_output(super::INTERACTION_FLAG_BEGIN, PhysicalPosition::new(0.0, 0.0));
        output.on_manipulation_output(0, PhysicalPosition::new(0.0, 4.0));
        output.on_manipulation_output(super::INTERACTION_FLAG_END, PhysicalPosition::new(0.0, 2.0));

        assert!(matches!(
            output.events.as_slice(),
            [
                super::WindowEvent::MouseWheel {
                    phase: TouchPhase::Started,
                    source: super::ScrollSource::Finger,
                    ..
                },
                super::WindowEvent::MouseWheel {
                    delta: super::MouseScrollDelta::PixelDelta(first),
                    phase: TouchPhase::Moved,
                    source: super::ScrollSource::Finger,
                    ..
                },
                super::WindowEvent::MouseWheel {
                    delta: super::MouseScrollDelta::PixelDelta(last),
                    phase: TouchPhase::Moved,
                    source: super::ScrollSource::Finger,
                    ..
                },
                super::WindowEvent::MouseWheel {
                    phase: TouchPhase::Ended,
                    source: super::ScrollSource::Finger,
                    ..
                }
            ] if first.y == 4.0 && last.y == 2.0
        ));
    }

    #[test]
    fn separate_manipulations_keep_the_end_start_boundary() {
        let mut output = InteractionOutput::default();
        output
            .on_manipulation_output(super::INTERACTION_FLAG_BEGIN, PhysicalPosition::new(0.0, 0.0));
        output.on_manipulation_output(super::INTERACTION_FLAG_END, PhysicalPosition::new(0.0, 0.0));
        output
            .on_manipulation_output(super::INTERACTION_FLAG_BEGIN, PhysicalPosition::new(0.0, 0.0));
        output.on_manipulation_output(0, PhysicalPosition::new(0.0, 5.0));

        let phases = output
            .events
            .iter()
            .filter_map(|event| match event {
                super::WindowEvent::MouseWheel { phase, source, .. }
                    if *source == super::ScrollSource::Finger =>
                {
                    Some(*phase)
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            phases,
            [TouchPhase::Started, TouchPhase::Ended, TouchPhase::Started, TouchPhase::Moved]
        );
    }

    #[test]
    fn native_inertia_handoff_keeps_the_finger_end_and_delta_sign() {
        let mut output = InteractionOutput::default();
        output
            .on_manipulation_output(super::INTERACTION_FLAG_BEGIN, PhysicalPosition::new(0.0, 0.0));
        output.on_manipulation_output(0, PhysicalPosition::new(0.0, 4.0));
        output.inertia_timer = 1;
        output.on_manipulation_output(
            super::INTERACTION_FLAG_INERTIA,
            PhysicalPosition::new(0.0, 3.0),
        );
        output.on_manipulation_output(
            super::INTERACTION_FLAG_INERTIA | super::INTERACTION_FLAG_END,
            PhysicalPosition::new(0.0, 0.0),
        );

        assert!(matches!(
            output.events.as_slice(),
            [
                super::WindowEvent::MouseWheel {
                    phase: TouchPhase::Started,
                    source: super::ScrollSource::Finger,
                    ..
                },
                super::WindowEvent::MouseWheel {
                    phase: TouchPhase::Moved,
                    source: super::ScrollSource::Finger,
                    ..
                },
                super::WindowEvent::MouseWheel {
                    phase: TouchPhase::Ended,
                    source: super::ScrollSource::Finger,
                    ..
                },
                super::WindowEvent::MouseWheel {
                    phase: TouchPhase::Started,
                    source: super::ScrollSource::Momentum,
                    ..
                },
                super::WindowEvent::MouseWheel {
                    delta: super::MouseScrollDelta::PixelDelta(delta),
                    phase: TouchPhase::Moved,
                    source: super::ScrollSource::Momentum,
                    ..
                },
                super::WindowEvent::MouseWheel {
                    phase: TouchPhase::Ended,
                    source: super::ScrollSource::Momentum,
                    ..
                }
            ] if delta.y == 3.0
        ));
    }

    #[test]
    fn contact_state_counts_only_active_touchpad_contacts() {
        let mut fingers = FingerScrollState::default();
        let mut first = pointer_info(super::POINTER_FLAG_INCONTACT);
        first.pointerInfo.pointerId = 10;
        let mut second = pointer_info(super::POINTER_FLAG_INCONTACT);
        second.pointerInfo.pointerId = 11;
        let mut lifted = pointer_info(super::POINTER_FLAG_UP);
        lifted.pointerInfo.pointerId = 12;
        assert!(!fingers.update_frame(&[first, second, lifted]));
        assert_eq!(fingers.contact_count, Some(2));
        assert_eq!(fingers.active_pointers, HashSet::from([10, 11]));
        assert!(fingers.update_frame(&[pointer_info(super::POINTER_FLAG_CANCELED)]));
        assert_eq!(fingers.contact_count, Some(0));
        assert!(fingers.active_pointers.is_empty());
    }

    #[test]
    fn pinch_scale_is_forwarded_as_logarithmic_magnification() {
        let mut output = InteractionOutput::default();
        output.on_pinch_output(0, 1.2);
        output.on_pinch_output(0, 0.8);
        output.on_pinch_output(super::INTERACTION_FLAG_END, 1.0);

        assert!(matches!(
            output.events.as_slice(),
            [
                super::WindowEvent::PinchGesture {
                    delta: first,
                    phase: TouchPhase::Started,
                    ..
                },
                super::WindowEvent::PinchGesture {
                    delta: second,
                    phase: TouchPhase::Moved,
                    ..
                },
                super::WindowEvent::PinchGesture {
                    delta: 0.0,
                    phase: TouchPhase::Ended,
                    ..
                }
            ] if (*first - 1.2f64.ln()).abs() < 1e-12 && (*second - 0.8f64.ln()).abs() < 1e-12
        ));
    }

    #[test]
    fn inertia_messages_are_the_documented_system_messages() {
        assert_eq!(super::REPORT_WINDOW_CONTENT_INERTIA_ORDINAL, 2695);
        assert_eq!(super::WM_STOPINERTIA, 0x023b);
        assert_eq!(super::WM_ENDINERTIA, 0x023c);
    }

    #[test]
    fn only_touchpad_multi_contact_clicks_are_suppressed() {
        assert!(should_suppress_primary_click_for(Some(super::IMDT_TOUCHPAD), Some(2)));
        assert!(!should_suppress_primary_click_for(Some(super::IMDT_TOUCHPAD), Some(1)));
        assert!(!should_suppress_primary_click_for(Some(super::IMDT_MOUSE), Some(2)));
        assert!(!should_suppress_primary_click_for(None, Some(2)));
    }

    #[test]
    fn suppressed_primary_press_consumes_its_release_and_new_press_resets_state() {
        let mut click = SuppressedPrimaryClick::default();

        assert!(click.press(true));
        assert!(click.take_release());
        assert!(!click.take_release());

        assert!(click.press(true));
        assert!(!click.press(false));
        assert!(!click.take_release());
    }

    #[test]
    fn system_module_path_comparison_is_case_insensitive_but_exact() {
        assert!(wide_paths_equal_ignore_ascii_case(
            &[b'C' as u16, b':' as u16, b'\\' as u16, b'W' as u16],
            &[b'c' as u16, b':' as u16, b'\\' as u16, b'w' as u16],
        ));
        assert!(!wide_paths_equal_ignore_ascii_case(
            &[b'C' as u16, b':' as u16, b'\\' as u16, b'W' as u16],
            &[b'C' as u16, b':' as u16, b'\\' as u16, b'X' as u16],
        ));
    }

    #[test]
    fn mouse_wheel_source_uses_current_message_device() {
        assert_eq!(
            scroll_source_for_device_type(true, Some(super::IMDT_MOUSE)),
            super::ScrollSource::Wheel
        );
        assert_eq!(
            scroll_source_for_device_type(true, Some(super::IMDT_TOUCHPAD)),
            super::ScrollSource::Unknown
        );
        assert_eq!(
            scroll_source_for_device_type(false, Some(super::IMDT_MOUSE)),
            super::ScrollSource::Unknown
        );
        assert_eq!(scroll_source_for_device_type(true, None), super::ScrollSource::Unknown);
    }
}
