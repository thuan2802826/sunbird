//! The user area's panel stack, where `phoenix.ui.addUserPanel` draws.
//!
//! `discord-desktop/src/ui/user_panel.rs` renders the stack that holds the
//! voice, activity and account panels above the channel list's foot, a div it
//! names `user-panels` (labelled "User status and settings"). The runtime marks
//! that render and catches the name through its `Div::id` detour, which puts
//! the plugin panels first among the stack's children. The stack's background
//! is a later child that would paint over them, so the runtime also takes the
//! render's last call, which wraps the finished stack into the element it
//! returns, and moves them to just before the account row there.
//!
//! From 2.0.101321 the stack is built outside GPUI, and the render that hosts
//! it names its own div `user-panels-host`, which the runtime marks instead.

use crate::{
   Found,
   index::{
      Index,
      Isa,
      Op,
      Reg,
      Step,
      flow,
   },
   locate::abi::{
      Abi,
      Arg,
   },
};

/// The div id the render gives the div plugin panels join.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Anchor {
   /// `user-panels`, the panel stack itself.
   Stack,
   /// `user-panels-host`, the div around the stack.
   Host,
}

impl Anchor {
   #[must_use]
   pub const fn id(self) -> &'static [u8] {
      match self {
         Self::Stack => b"user-panels",
         Self::Host => b"user-panels-host",
      }
   }
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct UserPanel {
   /// The render, which returns its element through the return slot and takes
   /// `&mut App` last.
   pub render:  usize,
   /// How many arguments the render takes, the return slot included.
   pub args:    usize,
   pub anchor:  Anchor,
   /// The render's call that wraps the finished stack `Div` into the returned
   /// element, which x86 builds redirect.
   pub wrap:    usize,
   /// What that call reaches, which arm64 builds hook and tell this call from
   /// the others by its return address.
   pub wrapper: usize,
}

/// The user panel render: the one function naming the `user-panels-host` div,
/// else the one naming the `user-panels` stack, with one caller (the user
/// panel view), so a shared helper is never taken.
pub fn user_panels(ix: &Index<'_>) -> Found<UserPanel> {
   let (render, anchor) = match ix.literal(Anchor::Host.id()).one("user panel host") {
      Ok(render) => (render, Anchor::Host),
      Err(_) => {
         (
            ix.literal(Anchor::Stack.id()).one("user panel render")?,
            Anchor::Stack,
         )
      },
   };
   let callers = render.callers();
   let count = callers.iter().count();
   if count != 1 {
      return Err(format!(
         "user panel render {render:?} has {count} callers, not 1"
      ));
   }
   let (wrap, target) = wrap_call(ix.isa, &render.flat_steps())
      .map_err(|err| format!("user panel render {render:?}: {err}"))?;
   let wrapper = render
      .through_outlined(target)
      .ok_or_else(|| format!("the wrap call at {wrap:#x} reaches no function"))?;
   // arm64 passes every argument in registers, where no stack read counts them.
   let args = crate::locate::stack_arity(ix, &render).unwrap_or(match anchor {
      Anchor::Stack => 5,
      Anchor::Host => 7,
   });
   if args > MOST_ARGS {
      return Err(format!(
         "user panel render {render:?} takes {args} arguments"
      ));
   }
   Ok(UserPanel {
      render: render.start,
      args,
      anchor,
      wrap,
      wrapper,
   })
}

/// The frame pointer Windows builds address the render's locals from, where
/// ELF builds use the stack pointer.
const RBP: Reg = 5;
/// How many steps into the render the prologue copies `sp`. Newer macOS
/// builds set up their frame 252 steps in, counting the stubs they outline.
const PROLOGUE: usize = 320;
/// A `call rel32` or `call [rip + slot]`, the calls `hook_call` redirects.
const CALL_LENS: [u8; 2] = [5, 6];
/// How many steps before the wrap call set up its arguments.
const SETUP: usize = 8;
/// The most arguments the runtime's detour forwards.
pub const MOST_ARGS: usize = 8;

/// The one call that takes the render's return slot and two of the render's
/// locals, the stack `Div` and the `Rc`, as its arguments, set up by the steps
/// just before it.
fn wrap_call(isa: Isa, steps: &[Step]) -> Result<(usize, usize), String> {
   let (Some(slot_reg), Some(div_reg), Some(rc_reg)) =
      (isa.slot(), isa.slot_arg(0), isa.slot_arg(1))
   else {
      return Err("no argument registers".to_owned());
   };
   // Windows arm64 frames over a page address their locals from a copy of
   // `sp` taken after `__chkstk`.
   let prologue = &steps[..steps.len().min(PROLOGUE)];
   let sp_copy = prologue.iter().find_map(|step| {
      match step.op {
         Op::Move { dst, src } if src == isa.sp() && isa == Isa::Aarch64 => Some(dst),
         _ => None,
      }
   });
   let frames = [
      Some(isa.sp()),
      sp_copy,
      (isa == (Isa::X86_64 { win64: true })).then_some(RBP),
   ];
   // Where the slot is in `slot_reg`, kept in a callee-saved register or
   // spilled to the frame and reloaded.
   let mut held = vec![false; steps.len()];
   let mut at = 0;
   flow::follow(isa, steps, slot_reg, |_, holds| {
      held[at] = holds(slot_reg);
      at += 1;
   });
   // The steps setting up the call at `at`: those after the previous call.
   let setup = |at: usize| {
      let from = at.saturating_sub(SETUP);
      let after = steps[from..at]
         .iter()
         .rposition(|step| matches!(step.op, Op::Call(_)))
         .map_or(from, |call| from + call + 1);
      &steps[after..at]
   };
   // What last wrote `reg` among `steps`.
   let last_write = |steps: &[Step], reg: Reg| {
      steps
         .iter()
         .rposition(|step| step.writes & 1 << reg != 0)
         .map(|at| (at, steps[at].op))
   };
   // Whether `reg` holds the address of one of the frame's locals, which
   // arm64 forms in two adds past 4 KB.
   let local = |steps: &[Step], reg: Reg| {
      let mut steps = steps;
      loop {
         match last_write(steps, reg) {
            Some((_, Op::Offset { base, .. })) if frames.contains(&Some(base)) => return true,
            Some((at, Op::Offset { base, .. })) if base == reg => steps = &steps[..at],
            _ => return false,
         }
      }
   };
   let sites = steps
      .iter()
      .enumerate()
      .filter(|&(at, call)| {
         let setup = setup(at);
         matches!(call.op, Op::Call(_))
            && (isa == Isa::Aarch64 || CALL_LENS.contains(&call.len))
            && held[at]
            && local(setup, div_reg)
            && local(setup, rc_reg)
      })
      .filter_map(|(_, call)| {
         match call.op {
            Op::Call(target) => Some((call.at, target)),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   match sites[..] {
      [site] => Ok(site),
      _ => Err(format!("{} wrap calls, not 1", sites.len())),
   }
}

/// Discord's `Node` GPUI-component bridge: builds a keyed component leaf
/// wrapping an `Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>` with a fresh
/// fallback node, and pushes it onto a `Node`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NodeComponent {
   /// `() -> node`, a fresh fallback node.
   pub node_new:  usize,
   /// `(out, key_ptr, key_len, rc, vtable, fallback_node) -> out`.
   pub component: usize,
   /// `(node, &component) -> node`, moving the component into `node`.
   pub push:      usize,
}

/// Where `MountSlot::AccountActions` buttons join the account row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AccountActions {
   /// Pre-2.0.101321 builds draw the account row as GPUI `Div`s inside the
   /// `user-panels` render, naming the microphone pair `account-input-pair`
   /// through `Div::id`.
   DivId,
   /// From 2.0.101321 the account row is a `Node` tree: `pair` builds the
   /// input (`0`) and output (`1`) button pairs, and `append` is the call
   /// adding the input pair to the actions row through `child_node`.
   Node {
      pair:       usize,
      append:     usize,
      child_node: usize,
      component:  NodeComponent,
   },
}

/// How many steps after a pair builder call its `child_node` append sits.
const PAIR_APPEND_REACH: usize = 16;

/// Locates where `MountSlot::AccountActions` buttons attach in the account row.
pub fn account_actions(ix: &Index<'_>) -> Found<AccountActions> {
   let panel = user_panels(ix)?;
   let input_pairs = funcs_loading(ix, b"account-input-pair");
   if panel.anchor == Anchor::Stack {
      return Ok(AccountActions::DivId);
   }

   let mutes = funcs_loading(ix, b"user-panel-mute");
   let pair = input_pairs
      .and(&mutes)
      .one("account input pair builder")?;
   let row = pair.callers().one("account row builder")?;
   let steps = row.flat_steps();
   let calls = steps
      .iter()
      .enumerate()
      .filter_map(|(at, step)| {
         let Op::Call(target) = step.op else {
            return None;
         };
         let resolved = row.through_outlined(target).unwrap_or(target);
         (resolved == pair.start).then_some(at)
      })
      .collect::<Vec<_>>();
   let [first, second] = calls[..] else {
      return Err(format!(
         "account row builder {row:?} calls pair builder {pair:?} {} times, not 2",
         calls.len()
      ));
   };
   let next_call = |after: usize| {
      steps[after + 1..]
         .iter()
         .take(PAIR_APPEND_REACH)
         .find_map(|step| {
            let Op::Call(target) = step.op else {
               return None;
            };
            let resolved = row.through_outlined(target).unwrap_or(target);
            Some((step.at, step.len, resolved))
         })
   };
   let (append, len, child0) =
      next_call(first).ok_or("no child_node call after account input pair")?;
   let (_, _, child1) = next_call(second).ok_or("no child_node call after account output pair")?;
   if child0 != child1 {
      return Err(format!(
         "account pairs append through different callees ({child0:#x} vs {child1:#x})"
      ));
   }
   if ix.isa != Isa::Aarch64 && !CALL_LENS.contains(&len) {
      return Err(format!(
         "account pair append call at {append:#x} is {len} bytes"
      ));
   }
   let component = node_component(ix)?;
   Ok(AccountActions::Node {
      pair: pair.start,
      append,
      child_node: child0,
      component,
   })
}

/// Every function loading `text` directly (pooled or NUL-terminated).
pub(crate) fn funcs_loading<'ix>(ix: &'ix Index<'ix>, text: &[u8]) -> crate::index::Funcs<'ix> {
   ix.funcs(
      ix.text(text)
         .into_iter()
         .flat_map(|hit| ix.loads_of(hit..hit + 1))
         .map(|(site, _)| site),
   )
}

/// Locates [`NodeComponent`] from Discord's tiny `row-ring` wrapper, which
/// constructs a fallback node, wraps a GPUI closure with key `"row-ring"`, and
/// pushes that component onto a `Node`.
pub fn node_component(ix: &Index<'_>) -> Found<NodeComponent> {
   let hits = ix.text(b"row-ring");
   let ring = funcs_loading(ix, b"row-ring").one("row-ring component builder")?;
   let steps = ring.flat_steps();
   let load_at = steps
      .iter()
      .position(|step| matches!(step.op, Op::Addr { target, .. } if hits.contains(&target)))
      .ok_or_else(|| format!("row-ring builder {ring:?} does not load row-ring"))?;

   let call_at = |step: &Step| {
      match step.op {
         Op::Call(target) => Some(ring.through_outlined(target).unwrap_or(target)),
         _ => None,
      }
   };
   let node_new = steps[..load_at]
      .iter()
      .rev()
      .find_map(call_at)
      .ok_or("no node_new call before row-ring")?;
   if steps[..load_at]
      .iter()
      .filter_map(call_at)
      .filter(|&callee| callee == node_new)
      .count()
      < 2
   {
      return Err(format!(
         "row-ring builder {ring:?} does not reuse node_new {node_new:#x}"
      ));
   }
   let mut after = steps[load_at + 1..].iter().filter_map(call_at);
   let wrapper = after
      .next()
      .ok_or("no component wrapper call after row-ring")?;
   let push = after.next().ok_or("no node push call after row-ring")?;

   let wrapper_func = ix.func(wrapper)?;
   let wrapper_steps = wrapper_func.flat_steps();
   // On arm64 the wrapper tail-calls the constructor; x86 calls it and returns.
   let tail = wrapper_steps.iter().find_map(|step| {
      match step.op {
         Op::Jump(target) if !(wrapper_func.start..wrapper_func.end).contains(&target) => {
            Some(wrapper_func.through_outlined(target).unwrap_or(target))
         },
         _ => None,
      }
   });
   let component = if let Some(target) = tail {
      target
   } else {
      let ret_at = wrapper_steps
         .iter()
         .rposition(|step| step.op == Op::Ret)
         .unwrap_or(wrapper_steps.len());
      wrapper_steps[..ret_at]
         .iter()
         .rev()
         .find_map(|step| {
            let Op::Call(target) = step.op else {
               return None;
            };
            Some(wrapper_func.through_outlined(target).unwrap_or(target))
         })
         .ok_or_else(|| format!("row-ring wrapper {wrapper:#x} calls no component constructor"))?
   };

   if component == wrapper || push == wrapper || node_new == push {
      return Err(format!(
         "row-ring component calls are not distinct (new={node_new:#x}, ctor={component:#x}, \
          push={push:#x})"
      ));
   }
   Abi::sret(&[Arg::Ptr, Arg::Scalar, Arg::Ptr, Arg::Ptr, Arg::Ptr]).check(
      ix,
      "NodeComponent::new",
      component,
   )?;
   Abi::plain(&[Arg::Ptr, Arg::Ptr]).check(ix, "NodeComponent::push", push)?;
   Ok(NodeComponent {
      node_new,
      component,
      push,
   })
}
