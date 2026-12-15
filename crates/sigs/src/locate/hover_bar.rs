//! The message hover toolbar (`hover_bar.rs`), where
//! `phoenix.ui.addMessageToolbarButton` draws.
//!
//! `hover_bar::render(props, theme, compact)` builds the row of action buttons
//! (`quick-emoji`, `react`, `edit`, `reply`, `forward`, `more`), labels it
//! `msg-bar-{message_id}`, and hands that row `Node` to `wrap(row, opacity)`,
//! which builds the `hover-bar` container (`MESSAGE_UTILITIES_A11Y_LABEL`).
//! Hooking `render` records `props.message_id`, and hooking `wrap` pushes a
//! keyed GPUI component leaf holding the plugin buttons onto `row` before it
//! is wrapped into `hover-bar`.

use crate::{
   Found,
   index::{
      Func,
      Index,
      Op,
   },
   locate::{
      abi::{
         Abi,
         Arg,
      },
      user_panel::{
         self,
         NodeComponent,
      },
   },
   one,
};

/// Upper bound on `HoverBarProps::message_id`'s byte offset.
const MAX_FIELD_OFFSET: isize = 0x200;

/// Located message hover toolbar entry, wrapper, `message_id` field offset,
/// and `Node` GPUI-component bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HoverBar {
   /// `hover_bar::render(props, theme, compact) -> node`.
   pub render:     usize,
   /// `hover_bar::wrap(row, opacity) -> node`.
   pub wrap:       usize,
   /// Byte offset of `message_id: u64` inside `props`.
   pub message_id: usize,
   pub component:  NodeComponent,
}

/// Locates [`HoverBar`] from the `hover-bar` container's id and a11y label.
pub fn hover_bar(ix: &Index<'_>) -> Found<HoverBar> {
   let bars = user_panel::funcs_loading(ix, b"hover-bar");
   let a11y = user_panel::funcs_loading(ix, b"MESSAGE_UTILITIES_A11Y_LABEL");
   let wrap = bars.and(&a11y).one("message hover bar wrapper")?;

   let caller_set = wrap.callers();
   let callers = caller_set.iter().collect::<Vec<_>>();
   if callers.is_empty() {
      return Err(format!("hover bar wrapper {wrap:?} has no callers"));
   }

   // `render` may tail-jump into an alternate branch that also calls `wrap`.
   // Keep only root callers that no other caller of `wrap` invokes or jumps to.
   let roots = callers
      .iter()
      .copied()
      .filter(|candidate| {
         !callers.iter().any(|other| {
            other.start != candidate.start && reaches(other, candidate.start)
         })
      })
      .collect::<Vec<_>>();
   let render = one("message hover bar render", &roots)?;

   let message_id = props_message_id(ix, &render)?;
   for branch in callers.iter().filter(|f| f.start != render.start) {
      let branch_off = props_message_id(ix, branch)?;
      if branch_off != message_id {
         return Err(format!(
            "hover bar render {render:?} reads message_id at +{message_id:#x}, branch {branch:?} \
             at +{branch_off:#x}"
         ));
      }
   }

   Abi::plain(&[Arg::Ptr]).check(ix, "hover_bar::wrap", wrap.start)?;
   Abi::plain(&[Arg::Ptr]).check(ix, "hover_bar::render", render.start)?;
   let component = user_panel::node_component(ix)?;

   Ok(HoverBar {
      render: render.start,
      wrap: wrap.start,
      message_id,
      component,
   })
}

/// Whether `caller` directly calls or tail-jumps to `target`.
fn reaches(caller: &Func<'_>, target: usize) -> bool {
   caller.flat_steps().iter().any(|step| {
      match step.op {
         Op::Call(dst) | Op::Jump(dst) => {
            caller.through_outlined(dst).unwrap_or(dst) == target
         },
         _ => false,
      }
   })
}

/// Decodes `props.message_id`'s offset from the unique 8-byte load off `arg0`
/// in `func`'s opening block (before the first branch, jump, or call).
fn props_message_id(ix: &Index<'_>, func: &Func<'_>) -> Found<usize> {
   let arg0 = ix.isa.arg(0).ok_or("no arg0 register")?;
   let mut aliases = vec![arg0];
   let mut offsets = Vec::new();
   for step in func.flat_steps() {
      match step.op {
         Op::Call(_) | Op::Branch(_) | Op::Jump(_) | Op::Ret => break,
         Op::Move { dst, src } if aliases.contains(&src) => {
            if !aliases.contains(&dst) {
               aliases.push(dst);
            }
         },
         Op::Load {
            base,
            offset,
            size: 8,
            ..
         } if aliases.contains(&base) && (0..MAX_FIELD_OFFSET).contains(&offset) => {
            if let Ok(off) = usize::try_from(offset)
               && !offsets.contains(&off)
            {
               offsets.push(off);
            }
         },
         _ => {
            aliases.retain(|&reg| step.writes & (1 << reg) == 0);
         },
      }
   }
   one("hover bar message_id offset", &offsets)
}
