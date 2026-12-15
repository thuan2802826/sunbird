//! Plugin icon buttons on the message hover toolbar, for
//! `phoenix.ui.addMessageToolbarButton`.
//!
//! A detour on `hover_bar::render` records `props.message_id` in thread-local
//! state, and a detour on `hover_bar::wrap` pushes a keyed GPUI component leaf
//! onto the bar's button row `Node` before it is wrapped into `hover-bar`.
//! When GPUI renders that leaf, it draws each registered button (SVG icon or
//! label fallback, with Mana `Clickable` tooltip) and dispatches presses to
//! plugins with that message's id off the UI thread.

use std::{
   cell::Cell,
   ffi::c_void,
   panic::{
      self,
      AssertUnwindSafe,
   },
   ptr,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
      mpsc,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::hover_bar;

use crate::{
   accessories,
   composer,
   gpui::{
      self,
      RawAnyElement,
      RawDiv,
      RcFnVtbl,
      gpui_px,
      gpui_rems,
      h_row,
      push_any,
      push_div,
      raw_div,
      str_to_any,
      style_div,
      svg_any,
   },
   js,
   modal,
};

/// A plugin button drawn on every message hover toolbar.
#[derive(Clone)]
pub struct Button {
   pub id:       u64,
   pub label:    String,
   pub tint:     Option<u32>,
   pub priority: i32,
   pub icon:     Option<&'static str>,
   /// Interned tooltip element id, `sunbird-hover-{id}`.
   element:      &'static str,
}

type RenderFn = unsafe extern "C" fn(*const u8, usize, usize) -> *mut c_void;
type WrapFn = unsafe extern "C" fn(*mut c_void, f32) -> *mut c_void;
type NodeNewFn = unsafe extern "C" fn() -> *mut c_void;
type NodeComponentFn = unsafe extern "C" fn(
   *mut u8,
   *const u8,
   usize,
   *mut gpui::RcInner,
   *const RcFnVtbl,
   *mut c_void,
) -> *mut u8;
type NodePushFn = unsafe extern "C" fn(*mut c_void, *mut u8) -> *mut c_void;

struct HoverNodeFns {
   node_new:  NodeNewFn,
   component: NodeComponentFn,
   push:      NodePushFn,
}

const HOVER_NODE_CAP: usize = 0x400;
const HOVER_NODE_KEY: &str = "sunbird-hover-actions";
const CURSOR_POINTING_HAND: u8 = 5;
const ALIGN_CENTER: u8 = 4;
const PAD_REMS: f32 = 0.375;
const GAP_REMS: f32 = 0.125;
const CLICK_SLOTS: usize = 256;

static READY: AtomicBool = AtomicBool::new(false);
static MSG_ID_OFFSET: AtomicUsize = AtomicUsize::new(0);
static ORIG_RENDER: OnceLock<RenderFn> = OnceLock::new();
static ORIG_WRAP: OnceLock<WrapFn> = OnceLock::new();
static NODE_FNS: OnceLock<HoverNodeFns> = OnceLock::new();
static BUTTONS: Mutex<Vec<Button>> = Mutex::new(Vec::new());
static NEXT_CLICK: AtomicU64 = AtomicU64::new(1);
static CLICKS: Mutex<[(u64, u64, u64); CLICK_SLOTS]> = Mutex::new([(0, 0, 0); CLICK_SLOTS]);

thread_local! {
   /// The message whose hover toolbar this thread is currently building.
   static CURRENT_MESSAGE: Cell<u64> = const { Cell::new(0) };
}

/// Whether message hover toolbar buttons can be drawn on this build.
#[must_use]
pub fn hooked() -> bool {
   READY.load(Ordering::Acquire)
}

/// Adds or replaces button `id` on the message hover toolbar and redraws.
pub fn set(id: u64, label: String, tint: Option<u32>, priority: i32, icon: Option<&'static str>) {
   let mut buttons = BUTTONS.lock().unwrap_or_else(PoisonError::into_inner);
   match buttons.iter_mut().find(|button| button.id == id) {
      Some(button) => {
         button.label = label;
         button.tint = tint;
         button.priority = priority;
         button.icon = icon;
      },
      None => {
         buttons.push(Button {
            id,
            label,
            tint,
            priority,
            icon,
            element: gpui::intern_str(&format!("sunbird-hover-{id}")),
         });
      },
   }
   buttons.sort_by_key(|button| button.priority);
   drop(buttons);
   accessories::invalidate_discord_windows();
}

/// Stops drawing the hover toolbar buttons with ids in `ids`.
pub fn remove(ids: &[u64]) {
   let mut buttons = BUTTONS.lock().unwrap_or_else(PoisonError::into_inner);
   let before = buttons.len();
   buttons.retain(|button| !ids.contains(&button.id));
   let changed = buttons.len() != before;
   drop(buttons);
   if changed {
      accessories::invalidate_discord_windows();
   }
}

/// Locates and hooks `hover_bar::render` and `hover_bar::wrap` from
/// [`crate::prepare`], before Discord's threads run.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("hover_bar::hover_bar", || hover_bar::hover_bar(ix)) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("hover bar: {err}, message toolbar buttons stay off");
         return;
      },
   };
   let ctor = match crate::sret_wrap(found.component.component) {
      Ok(ctor) => ctor,
      Err(err) => {
         log::warn!("hover bar: {err}, message toolbar buttons stay off");
         return;
      },
   };
   // SAFETY: `found.component` was located and ABI-checked against Discord's
   // `row-ring` GPUI component bridge.
   let fns = unsafe {
      HoverNodeFns {
         node_new:  std::mem::transmute::<usize, NodeNewFn>(found.component.node_new),
         component: std::mem::transmute::<usize, NodeComponentFn>(ctor),
         push:      std::mem::transmute::<usize, NodePushFn>(found.component.push),
      }
   };
   let _ = NODE_FNS.set(fns);
   MSG_ID_OFFSET.store(found.message_id, Ordering::Release);

   // SAFETY: runs from `prepare` before Discord's threads; `render_detour` and
   // `wrap_detour` match the located signatures.
   let Some(orig_render) = (unsafe {
      crate::hook::<RenderFn>(
         image,
         found.render,
         render_detour as *const () as usize,
         "hover bar: render hook failed",
      )
   }) else {
      return;
   };
   let _ = ORIG_RENDER.set(orig_render);

   // SAFETY: as above.
   let Some(orig_wrap) = (unsafe {
      crate::hook::<WrapFn>(
         image,
         found.wrap,
         wrap_detour as *const () as usize,
         "hover bar: wrap hook failed",
      )
   }) else {
      return;
   };
   let _ = ORIG_WRAP.set(orig_wrap);

   READY.store(true, Ordering::Release);
   log::info!(
      "hover bar: hooked render @ {:#x} (msg_id +{:#x}), wrap @ {:#x}",
      found.render,
      found.message_id,
      found.wrap
   );
}

unsafe extern "C" fn render_detour(props: *const u8, a1: usize, a2: usize) -> *mut c_void {
   let orig = *ORIG_RENDER.wait();
   let message_id = if props.is_null() {
      0
   } else {
      let off = MSG_ID_OFFSET.load(Ordering::Relaxed);
      // SAFETY: `props` is Discord's live `&HoverBarProps` and `off` was
      // decoded from `render`'s opening `message_id` read.
      unsafe { props.add(off).cast::<u64>().read_unaligned() }
   };
   let prev = CURRENT_MESSAGE.replace(message_id);
   // SAFETY: forwards `hover_bar::render`'s arguments verbatim.
   let out = unsafe { orig(props, a1, a2) };
   CURRENT_MESSAGE.set(prev);
   out
}

unsafe extern "C" fn wrap_detour(row: *mut c_void, opacity: f32) -> *mut c_void {
   let orig = *ORIG_WRAP.wait();
   let message_id = CURRENT_MESSAGE.get();
   let row = if message_id != 0 {
      push_hover_node(row, message_id)
   } else {
      row
   };
   // SAFETY: forwards `hover_bar::wrap`'s arguments verbatim.
   unsafe { orig(row, opacity) }
}

/// Pushes a keyed GPUI component leaf holding the plugin hover buttons onto
/// the bar's button row `node`.
fn push_hover_node(node: *mut c_void, message_id: u64) -> *mut c_void {
   if node.is_null() || !gpui::located() {
      return node;
   }
   let empty = BUTTONS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .is_empty();
   if empty {
      return node;
   }
   let Some(fns) = NODE_FNS.get() else {
      return node;
   };
   let Some(rc) = gpui::alloc_rc_u64(message_id) else {
      return node;
   };
   let mut element = gpui::Scratch::<HOVER_NODE_CAP>::zeroed();
   // SAFETY: `fns` was located and ABI-checked from `row-ring`; `rc` carries
   // `message_id` and is owned by the component; `push` moves `element` into
   // `node`.
   unsafe {
      let fallback = (fns.node_new)();
      (fns.component)(
         element.as_mut_ptr(),
         HOVER_NODE_KEY.as_ptr(),
         HOVER_NODE_KEY.len(),
         rc,
         &raw const HOVER_NODE_VTBL,
         fallback,
      );
      (fns.push)(node, element.as_mut_ptr())
   }
}

const unsafe extern "C" fn noop_drop(_data: *mut u8) {}

static HOVER_NODE_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: noop_drop as *const c_void,
   ..RcFnVtbl::for_u64(call_hover_node as *const c_void)
};

fn render_hover_element(message_id: u64, app: usize) -> Option<RawAnyElement> {
   let element = panic::catch_unwind(AssertUnwindSafe(|| {
      gpui::with_app(ptr::with_exposed_provenance_mut(app), || {
         let row = build_hover_row(message_id)?;
         gpui::div_any(row)
      })
   }))
   .ok()
   .flatten();
   element.or_else(|| gpui::div_any(raw_div()?))
}

/// `Fn::call(&self, (&mut Window, &mut App)) -> AnyElement` on x86-64.
#[cfg(not(arm64_desktop))]
unsafe extern "C" fn call_hover_node(
   out: *mut RawAnyElement,
   data: *const u64,
   _window: usize,
   app: usize,
) -> *mut RawAnyElement {
   // SAFETY: `data` points to the `u64` message id stored by `alloc_rc_u64`.
   let message_id = if data.is_null() { 0 } else { unsafe { *data } };
   if let Some(element) = render_hover_element(message_id, app) {
      // SAFETY: `out` is Discord's `AnyElement` return slot.
      unsafe { out.write(element) };
   }
   out
}

/// `Fn::call(&self, (&mut Window, &mut App)) -> AnyElement` on arm64.
#[cfg(arm64_desktop)]
unsafe extern "C" fn call_hover_node(
   data: *const u64,
   _window: usize,
   app: usize,
) -> RawAnyElement {
   // SAFETY: `data` points to the `u64` message id stored by `alloc_rc_u64`.
   let message_id = if data.is_null() { 0 } else { unsafe { *data } };
   render_hover_element(message_id, app).unwrap_or_else(RawAnyElement::zeroed)
}

fn build_hover_row(message_id: u64) -> Option<RawDiv> {
   let buttons = BUTTONS.lock().unwrap_or_else(PoisonError::into_inner);
   if buttons.is_empty() {
      return None;
   }
   let mut row = h_row(0.0, false)?;
   style_div(&mut row, |s| {
      s.lengths(&s.at.gap, gpui_rems(GAP_REMS));
      s.set(s.at.align_items, ALIGN_CENTER);
   });
   for button in buttons.iter() {
      if let Some(cell) = icon_cell(button, message_id)
         && let Some(mut wrapped) = composer::buttons::wrap_tooltip(cell, button.element, &button.label)
      {
         push_any(&mut row, &mut wrapped);
      }
   }
   drop(buttons);
   Some(row)
}

fn register_click(button_id: u64, message_id: u64) -> u64 {
   let click_id = NEXT_CLICK.fetch_add(1, Ordering::Relaxed);
   let slot = usize::from(click_id.to_le_bytes()[0]);
   CLICKS.lock().unwrap_or_else(PoisonError::into_inner)[slot] = (click_id, button_id, message_id);
   click_id
}

fn icon_cell(button: &Button, message_id: u64) -> Option<RawDiv> {
   let color = button.tint.map_or_else(
      || crate::mana_theme::color_to_hsla(crate::mana_theme::sunbird_palette().icon, None),
      gpui::argb_to_hsla,
   );
   let mut cell = h_row(0.0, false)?;
   style_div(&mut cell, |s| {
      s.set(s.at.mouse_cursor, CURSOR_POINTING_HAND);
      s.lengths(&s.at.padding, gpui_rems(PAD_REMS));
      s.lengths(&s.at.corner_radii, gpui_rems(0.25));
   });
   if let Some(mut icon) = button
      .icon
      .and_then(|path| svg_any(path, gpui_rems(composer::buttons::ICON_REMS), color))
   {
      push_any(&mut cell, &mut icon);
   } else {
      let mut label = raw_div()?;
      style_div(&mut label, |s| {
         s.length(s.at.font_size, gpui_px(13.0));
         s.length(s.at.line_height, gpui_px(18.0));
         s.hsla(s.at.text_color, color);
      });
      let mut text = str_to_any(&button.label)?;
      push_any(&mut label, &mut text);
      cell = push_div(cell, label);
   }
   let click_id = register_click(button.id, message_id);
   modal::listen_mouse_down(
      &mut cell,
      ptr::without_provenance_mut(usize::try_from(click_id).unwrap_or(0)),
      &MOUSE_VTBL,
   );
   Some(cell)
}

static MOUSE_VTBL: RcFnVtbl = RcFnVtbl::zst(mouse_press as *const c_void);

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`.
unsafe fn mouse_press(
   data: *const u8,
   _event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   app: *mut u8,
) {
   let _ = panic::catch_unwind(|| {
      if phase == modal::PHASE_BUBBLE && modal::hovered(hitbox, window) {
         let click_id = u64::try_from(data.addr()).unwrap_or(0);
         let slot = usize::from(click_id.to_le_bytes()[0]);
         let target = {
            let table = CLICKS.lock().unwrap_or_else(PoisonError::into_inner);
            let (stored, button_id, message_id) = table[slot];
            (stored == click_id).then_some((button_id, message_id))
         };
         if let Some(target) = target {
            // SAFETY: `app` is the live `&mut App` GPUI handed this listener.
            unsafe { modal::stop_propagation(app) };
            let _ = worker().send(target);
         }
      }
   });
}

fn worker() -> &'static mpsc::Sender<(u64, u64)> {
   static WORKER: OnceLock<mpsc::Sender<(u64, u64)>> = OnceLock::new();
   WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<(u64, u64)>();
      let _ = std::thread::Builder::new()
         .name("sunbird-hover-bar".to_owned())
         .spawn(move || {
            while let Ok((button_id, message_id)) = rx.recv() {
               if let Some(engine) = phoenix_runtime::engine() {
                  js::ui::press_message_toolbar_button(&engine, button_id, message_id);
               }
            }
         });
      tx
   })
}
