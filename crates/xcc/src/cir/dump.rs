//! `cir` written down.
//!
//! **Two audiences, and they have separated.** `instruction` is production: it is what `--explain` prints, and what
//! `cir_listing` hands to the `--explain` report. The *whole-module* dump (`dump`, `dump_func`, `terminator`) is a test's
//! instrument - three tests in `cir/mod.rs` pin the text a hand-built function writes - so it is `#[cfg(test)]` and a
//! release build does not carry it. The module doc used to say a harness could compare two back ends' text and that a person
//! could read it without a debugger; `--explain` is what that person uses now, and no harness ever did.

// The imports the whole-module dump needs are a test's too, and gated with it.
#[cfg(test)]
use std::fmt::Write;

use crate::intern::Interner;
use crate::types::TypeId;

#[cfg(test)]
use super::{Block, Module, Term};
use super::{Func, Inst, Value};

/// Write a whole module: its globals, then its functions.
#[cfg(test)]
pub fn dump(module: &Module, names: &Interner) -> String {
    let mut out = String::new();
    for global in &module.globals {
        let ty = module.types.describe_with(global.ty, names);
        let state = if global.defined { "" } else { " extern" };
        let bytes = global.init.as_ref().map_or(0, Vec::len);
        let _ = writeln!(out, "global {}: {ty}{state} ({bytes} bytes)", global.name);
    }
    for func in &module.funcs {
        dump_func(&mut out, &module.types, names, func);
    }
    out
}

/// Write one function.
#[cfg(test)]
pub fn dump_func(out: &mut String, types: &crate::types::Types, names: &Interner, func: &Func) {
    let params: Vec<String> = func
        .params()
        .iter()
        .map(|param| {
            format!(
                "v{}: {}",
                param.0,
                type_text(types, names, value_ty(func, *param))
            )
        })
        .collect();
    let result = type_text(types, names, func.result);
    let _ = writeln!(
        out,
        "func {}({}) -> {result}",
        names.resolve(func.name),
        params.join(", ")
    );
    for (index, block) in func.blocks.iter().enumerate() {
        let handle = Block(index as u32);
        let entry = if handle == func.entry { " (entry)" } else { "" };
        let params: Vec<String> = block
            .params
            .iter()
            .map(|param| {
                format!(
                    "v{}: {}",
                    param.0,
                    type_text(types, names, value_ty(func, *param))
                )
            })
            .collect();
        if params.is_empty() {
            let _ = writeln!(out, "block{index}{entry}:");
        } else {
            let _ = writeln!(out, "block{index}{entry}({}):", params.join(", "));
        }
        for inst in &block.insts {
            let _ = writeln!(out, "  {}", instruction(types, names, func, inst));
        }
        if let Some(term) = &block.term {
            let _ = writeln!(out, "  {}", terminator(term));
        }
    }
}

fn value_ty(func: &Func, value: Value) -> TypeId {
    func.value(value).ty
}

fn type_text(types: &crate::types::Types, names: &Interner, ty: TypeId) -> String {
    types.describe_with(ty, names)
}

/// One instruction, written on one line: what `dump_func` prints, and what `--explain` puts
/// next to the source line it came from. Public to the crate because a second reader (the
/// explanation) should not have a second spelling of the same instruction.
pub(crate) fn instruction(
    types: &crate::types::Types,
    names: &Interner,
    func: &Func,
    inst: &Inst,
) -> String {
    let v = |value: Value| format!("v{}", value.0);
    let ty = |ty: TypeId| type_text(types, names, ty);
    match inst {
        Inst::StackMark { result, .. } => format!("{} = stackmark", v(*result)),
        Inst::StackRestore { mark, .. } => format!("stackrestore {}", v(*mark)),
        Inst::StackAlloc { result, size, .. } => {
            format!("{} = stackalloc {}", v(*result), v(*size))
        }
        Inst::Const {
            result,
            ty: of,
            bits,
            ..
        } => {
            format!("{} = const {} {bits}", v(*result), ty(*of))
        }
        Inst::SegmentRead {
            result,
            segment,
            address,
            ..
        } => format!(
            "{} = read_{} [{}]",
            v(*result),
            match segment {
                crate::cir::Segment::Fs => "fs",
                crate::cir::Segment::Gs => "gs",
            },
            v(*address)
        ),
        Inst::AtomicCas {
            result,
            pointer,
            expected,
            desired,
            ..
        } => format!(
            "{} = atomic_cas {} {} {} {}",
            v(*result),
            v(*pointer),
            v(*expected),
            v(*desired),
            ""
        )
        .trim_end()
        .to_string(),
        Inst::Slot { result, ty: of, .. } => {
            format!("{} = slot {}", v(*result), ty(*of))
        }
        Inst::Load {
            result,
            ty: of,
            address,
            ..
        } => format!("{} = load {}, {}", v(*result), ty(*of), v(*address)),
        Inst::VaStart { result, skip, .. } => {
            format!("v{} = va_start {} parameters", result.0, skip)
        }
        Inst::VaArg {
            result, list, ty, ..
        } => format!(
            "v{} = va_arg {} as {}",
            result.0,
            list.0,
            types.describe(*ty)
        ),
        Inst::Store { address, value, .. } => format!("store {}, {}", v(*value), v(*address)),
        Inst::Binary {
            result,
            op,
            ty: of,
            left,
            right,
            ..
        } => format!(
            "{} = {} {} {}, {}",
            v(*result),
            op.as_str(),
            ty(*of),
            v(*left),
            v(*right)
        ),
        Inst::Compare {
            result,
            op,
            ty: of,
            left,
            right,
            ..
        } => format!(
            "{} = cmp {} {} {}, {}",
            v(*result),
            op.as_str(),
            ty(*of),
            v(*left),
            v(*right)
        ),
        Inst::Unary {
            result,
            op,
            ty: of,
            value,
            ..
        } => format!("{} = {} {} {}", v(*result), op.as_str(), ty(*of), v(*value)),
        Inst::Convert {
            result,
            op,
            from,
            to,
            value,
            ..
        } => format!(
            "{} = {} {} to {} {}",
            v(*result),
            op.as_str(),
            ty(*from),
            ty(*to),
            v(*value)
        ),
        Inst::Call {
            result,
            callee,
            args,
            ..
        } => {
            let args: Vec<String> = args.iter().map(|arg| v(*arg)).collect();
            match result {
                Some(result) => format!(
                    "{} = call {} {}({})",
                    v(*result),
                    ty(value_ty(func, *result)),
                    v(*callee),
                    args.join(", ")
                ),
                None => format!("call void {}({})", v(*callee), args.join(", ")),
            }
        }
        Inst::GlobalAddress { result, name, .. } => {
            format!("{} = addr {}", v(*result), name)
        }
    }
}

#[cfg(test)]
fn terminator(term: &Term) -> String {
    let v = |value: Value| format!("v{}", value.0);
    let args = |args: &[Value]| -> String {
        if args.is_empty() {
            String::new()
        } else {
            let spelled: Vec<String> = args.iter().map(|arg| v(*arg)).collect();
            format!("({})", spelled.join(", "))
        }
    };
    match term {
        Term::Return { value, .. } => match value {
            Some(value) => format!("return {}", v(*value)),
            None => "return".to_owned(),
        },
        Term::Jump {
            target, args: to, ..
        } => {
            format!("jump block{}{}", target.0, args(to))
        }
        Term::Branch {
            condition,
            then,
            otherwise,
            ..
        } => format!(
            "br {}, block{}{}, block{}{}",
            v(*condition),
            then.0 .0,
            args(&then.1),
            otherwise.0 .0,
            args(&otherwise.1)
        ),
        // Two words for two facts, because a reader of the dump needs to tell "nothing arrives
        // here" from "arriving here is undefined behaviour".
        Term::Trap { .. } => "trap".to_owned(),
        Term::Unreachable { .. } => "unreachable".to_owned(),
    }
}
