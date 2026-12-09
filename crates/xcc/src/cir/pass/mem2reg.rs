//! `mem2reg`: the slots whose address never escapes become values.
//!
//! The front end is deliberately memory-shaped - every local is a stack slot, every read a load,
//! every write a store (ADR-002's invariant, and the reason the parser needs no SSA bookkeeping).
//! That is right for a compiler with one pass and one back end, and wrong for the code: a local
//! stored once and read five times costs six instructions where one would do, and Borland's back
//! end was already avoiding that in 1991.
//!
//! A slot is promotable when **its address never escapes**: every use of the address - or of any
//! bitcast of it, the addresses `cir` computes with - is a load's or a store's `address`, or the
//! next bitcast in the chain. A slot whose address is passed to a function, returned, or added to is
//! memory someone else can see, and it stays memory.
//!
//! Everything else is the classic construction:
//!
//! 1. **Where the values meet.** A slot stored in two blocks needs a block parameter where their
//!    paths join: the iterated dominance frontier of the store blocks names those blocks, and each
//!    gets a parameter of the slot's type.
//! 2. **What reaches where.** A dataflow fixpoint gives, for every block, the value the slot holds
//!    on entry - the block's parameter when it has one, else the value all its predecessors agree
//!    on. Walking a block's instructions with that gives each load what the store before it left,
//!    and each edge what the successor's parameter receives.
//! 3. **Replace and remove.** Each promoted load's result becomes its value (transitively - a load
//!    can be another slot's stored value), then the loads, the stores, the slots and the bitcasts
//!    that named them go.
//!
//! A slot stays memory when the proof does not hold: a type mismatch (a pun through a union is
//! memory's job), or a load with no value on some path (C calls that an indeterminate value, and
//! this pass does not guess).

use std::collections::{HashMap, HashSet};

use super::super::{Block, ConvertOp, Func, Inst, Term, Value};

/// One step of the rename walk: enter a block, or leave it and drop what it pushed.
enum Frame {
    Enter(Block),
    Leave(usize),
}

/// What a slot holds at some point: a value the code computed, or the parameter a block receives.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Current {
    Value(Value),
    Phi(Block),
}

/// Promote what this function allows. Answers how many stack slots were removed.
pub fn run(func: &mut Func, types: &crate::types::Types) -> usize {
    // A load nobody reads is not a read: the front end emits one to evaluate an assignment's
    // target, and treating it as a use vetoes every `int s; s = f();` in the corpus.
    let used = used_values(func);
    let chains = address_chains(func);
    let escaped = escaping_slots(func, &chains);
    // **The frontier is quadratic in blocks, so it is built only for a function that has something
    // to promote.** Most functions in a big translation unit have no promotable slot at all, and
    // hoisting the frontier above this check made every one of them pay for a pass they skip - the
    // first version of this change measured *worse* than the code it replaced on small functions
    // (544 ms became 3 297 at n = 2 000) while still winning on sqlite. The early return is what
    // makes both true at once.
    let candidates: Vec<Value> = slots_of(func)
        .into_iter()
        .filter(|slot| !escaped.contains(slot))
        .collect();
    if candidates.is_empty() {
        return 0;
    }
    let tree = func.dominator_tree();
    let successors = successors_of(func);

    // One pass for the predecessors, and the frontier reads them: it used to ask per block, which
    // was a scan of every block for every block plus a `Vec` per ask.
    let predecessors = predecessors_of(func);
    let frontiers = dominance_frontiers(func, &tree, &predecessors);
    let children = children_of(func, &tree);
    let shape = Shape {
        func,
        types,
        chains: &chains,
        used: &used,
        successors: &successors,
        frontiers: &frontiers,
        children: &children,
    };
    // **One scan for every slot, not one scan per slot.** `plan_slot` used to walk the function's
    // whole instruction list to find the loads and stores of *one* slot, and `run` called it once
    // per slot - so a function with fifty locals was scanned fifty times. That is the quadratic the
    // first timing measurement found: 10.7 s of `sqlite3.c`'s 19 s, in a pass that is otherwise
    // linear. The index costs one pass and holds the same two facts per slot.
    let uses = slot_uses(func, &chains);
    // The name of each named slot, found once. The provenance below needs it and so does the count; two scans
    // would be two chances to disagree about which slots are named.
    let slot_names: std::collections::HashMap<Value, crate::intern::Symbol> = func
        .blocks
        .iter()
        .flat_map(|block| block.insts.iter())
        .filter_map(|inst| match inst {
            Inst::Slot {
                result,
                name: Some(name),
                ..
            } => Some((*result, *name)),
            _ => None,
        })
        .collect();
    // **The count that decides whether 11.4c is worth building.** A debug location list for a promoted local is
    // exact only when the variable is one value for one stretch, which is the slot with exactly one store;
    // a slot stored twice is several values joined by block parameters and needs a list per value. `XCC_LOCALS`
    // prints the three columns, because the plan should be built on this number and not on the assumption that
    // single-store locals are common (`M232`).
    //
    // **The whole block is gated, not just the increment.** The first version gated `note_slot_stores` alone and
    // left the `HashSet` and the scan of every instruction running in every release build, once per function, to
    // feed a number no release build can print - `M199`'s defect, in a new place (`M232` review).
    #[cfg(debug_assertions)]
    {
        for slot in slot_names.keys() {
            // One store per block, so the map's length is the number of stores.
            note_slot_stores(uses.get(slot).map_or(0, |uses| uses.stores_at));
        }
    }
    let empty = SlotUse::default();
    let mut plans: Vec<Plan> = Vec::new();
    // Collected here and moved onto the function after the loop: the plans borrow `func`, so the function cannot
    // be written while they are alive.
    let mut variables: Vec<crate::cir::VariableDebug> = Vec::new();
    for slot in candidates {
        let uses = uses.get(&slot).unwrap_or(&empty);
        if let Some(plan) = plan_slot(&shape, slot, uses) {
            if !plan.replace.is_empty() {
                // **The provenance, recorded where the name and the value are both in hand.** One store means one
                // value, so the variable *is* that value for its whole live range - which is the case `M232`
                // measured at 58% of `sqlite3.c`'s named slots. A slot stored twice becomes several values joined
                // by block parameters, and describing it needs a list per value: absent rather than approximate.
                // **A name is described whatever its store count**: the values it took are the ranges a
                // debugger's list needs, and `M232` measured 3 170 named slots in `sqlite3.c` with more than one
                // store - the majority of the ones that were silently absent (`M242`).
                if let Some(name) = slot_names.get(&slot) {
                    if !uses.stored.is_empty() {
                        variables.push(crate::cir::VariableDebug {
                            name: *name,
                            ty: plan.ty,
                            values: uses.stored.clone(),
                        });
                    }
                }
                plans.push(plan);
            }
        }
    }
    if plans.is_empty() {
        return 0;
    }
    let promoted = apply(func, &chains, &plans);
    func.variables = variables;
    promoted
}

/// How many stores a named slot had: none, exactly one, or more. Read by `XCC_LOCALS`.
static SLOT_STORES: [std::sync::atomic::AtomicU64; 3] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

#[cfg(debug_assertions)]
fn note_slot_stores(stores: usize) {
    std::sync::atomic::AtomicU64::fetch_add(
        &SLOT_STORES[stores.min(2)],
        1,
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Print the named slots by how many stores they had, if the environment asked for it.
pub fn report_slot_stores() {
    use std::sync::atomic::Ordering::Relaxed;
    if std::env::var("XCC_LOCALS").is_err() {
        return;
    }
    // **A release build counted nothing**, and printing three zeros there reads as "measured, and the answer is
    // zero" - which is the shape this project keeps finding: a skip that cannot be told from a result.
    if !cfg!(debug_assertions) {
        eprintln!("STORES not counted in a release build");
        return;
    }
    eprintln!("STORES none {}", SLOT_STORES[0].load(Relaxed));
    eprintln!("STORES one {}", SLOT_STORES[1].load(Relaxed));
    eprintln!("STORES many {}", SLOT_STORES[2].load(Relaxed));
}

/// One slot's promotion: the parameters it needs, what each load becomes, and what each edge feeds.
struct Plan {
    /// The type the slot holds - the pointee of its address.
    ty: crate::types::TypeId,
    /// The stack slot whose address this pass promotes.
    slot: Value,
    /// The block parameters it needs.
    phis: HashSet<Block>,
    /// What each load's result becomes.
    replace: HashMap<Value, Current>,
    /// What an edge feeds a parameter: `(predecessor, successor)` -> the value.
    incoming: HashMap<(Block, Block), Current>,
}

/// Plan one slot's promotion, or `None` when the proof does not hold.
/// What every slot's plan needs from the function: the address chains, the values in use, the
/// dominator tree and the shape of the graph. One borrow, so planning a slot takes two arguments
/// rather than eight.
struct Shape<'a> {
    func: &'a Func,
    types: &'a crate::types::Types,
    chains: &'a HashMap<Value, Value>,
    used: &'a HashSet<Value>,
    successors: &'a [Vec<Block>],
    /// The dominance frontier of every block, computed **once per function**: it depends on the
    /// block graph and the dominator tree, not on which slot is being planned, and building it per
    /// slot was the second quadratic this pass had - the frontier walk is quadratic in blocks, and
    /// sqlite's larger functions have hundreds.
    frontiers: &'a [Vec<Block>],
    /// The dominator tree's children, once, for the same reason.
    children: &'a [Vec<Block>],
}

fn plan_slot(shape: &Shape<'_>, slot: Value, uses: &SlotUse) -> Option<Plan> {
    let Shape {
        func,
        types,
        chains,
        used,
        successors,
        frontiers,
        children,
    } = *shape;
    // The slot's value is a *pointer* to the object it holds: the type a load produces and a
    // store takes is what the pointee is.
    let ty = types.pointee(func.value(slot).ty);
    // The slot's stores and loads, already found: this function used to walk every instruction of
    // the function for each slot, which is the quadratic `run`'s comment describes.
    let stores = &uses.stores;
    let loads = &uses.loads;
    if stores.is_empty() || loads.is_empty() {
        return None;
    }
    // A load of another type than the slot is a pun (`u.i = x; return u.c;`), and memory is what
    // makes it work: nothing about SSA would keep it working.
    if loads
        .iter()
        .any(|(_, result, _)| func.value(*result).ty != ty)
    {
        return None;
    }

    // 1. Where the values meet: the iterated dominance frontier of the store blocks - the frontier
    //    itself came in with the shape, because it is the function's fact rather than this slot's.
    let mut phis: HashSet<Block> = HashSet::new();
    let mut worklist: Vec<Block> = stores.keys().copied().collect();
    let mut queued: HashSet<Block> = worklist.iter().copied().collect();
    while let Some(block) = worklist.pop() {
        for meet in frontiers[block.0 as usize].iter().copied() {
            if !phis.insert(meet) {
                continue;
            }
            if !queued.contains(&meet) {
                queued.insert(meet);
                worklist.push(meet);
            }
        }
    }

    // 2. The rename: walk the dominator tree, keeping a stack of what the slot holds. A block's
    //    parameter is pushed on entry, a store pushes its value, and a load takes the top - which
    //    is the value of the last store that dominates it, exactly what C says. A dataflow
    //    fixpoint over predecessors cannot answer this: a loop's back edge would have to know the
    //    loop's own value to compute it.
    let mut values: Vec<Current> = Vec::new();
    let mut replace: HashMap<Value, Current> = HashMap::new();
    let mut incoming: HashMap<(Block, Block), Current> = HashMap::new();
    let mut frames: Vec<Frame> = vec![Frame::Enter(func.entry)];
    while let Some(frame) = frames.pop() {
        match frame {
            Frame::Enter(block) => {
                let base = values.len();
                if phis.contains(&block) {
                    values.push(Current::Phi(block));
                }
                for inst in &func.blocks[block.0 as usize].insts {
                    match inst {
                        Inst::Load {
                            result, address, ..
                        } if chains.get(address).copied() == Some(slot) => {
                            if !used.contains(result) {
                                continue;
                            }
                            // A load with no value on this path is C's indeterminate value, and
                            // this pass does not guess: no plan, and the slot stays memory.
                            replace.insert(*result, values.last().copied()?);
                        }
                        Inst::Store { address, value, .. }
                            if chains.get(address).copied() == Some(slot) =>
                        {
                            values.push(Current::Value(*value));
                        }
                        _ => {}
                    }
                }
                for successor in successors[block.0 as usize].iter().copied() {
                    if phis.contains(&successor) {
                        incoming.insert((block, successor), values.last().copied()?);
                    }
                }
                frames.push(Frame::Leave(base));
                for child in children[block.0 as usize].iter().rev() {
                    frames.push(Frame::Enter(*child));
                }
            }
            Frame::Leave(base) => values.truncate(base),
        }
    }

    Some(Plan {
        ty,
        slot,
        phis,
        replace,
        incoming,
    })
}

/// The dominance frontier of every block: where a value defined in it may meet another from a
/// different path.
///
/// **`Vec` indexed by block, not `HashMap` keyed by it.** A map costs a heap allocation for the table
/// plus one per `HashSet`; this costs one for the outer `Vec` and one per non-empty entry, and needs no
/// hashing. `M171` measured the pass pipeline at 53% of sqlite's allocations with these shapes at the
/// centre of it, and the count is what `tests/allocations.rs` guards.
fn dominance_frontiers(
    func: &Func,
    tree: &[Option<Block>],
    predecessors: &[Vec<Block>],
) -> Vec<Vec<Block>> {
    let mut frontiers: Vec<Vec<Block>> = vec![Vec::new(); func.blocks.len()];
    for (index, _) in func.blocks.iter().enumerate() {
        let block = Block(index as u32);
        let incoming = &predecessors[index];
        if incoming.len() < 2 {
            continue;
        }
        let stop = tree[block.0 as usize];
        for predecessor in incoming {
            let mut runner = Some(*predecessor);
            while let Some(here) = runner {
                if Some(here) == stop {
                    break;
                }
                // A frontier is a *set*; a list that admitted duplicates would make the worklist in
                // `plan_slot` visit the same block twice per predecessor, and the lists are short.
                let at = &mut frontiers[here.0 as usize];
                if !at.contains(&block) {
                    at.push(block);
                }
                runner = tree[here.0 as usize];
            }
        }
    }
    frontiers
}

/// The dominator tree's children, by parent, indexed the same way and for the same reason.
fn children_of(func: &Func, tree: &[Option<Block>]) -> Vec<Vec<Block>> {
    let mut children: Vec<Vec<Block>> = vec![Vec::new(); func.blocks.len()];
    for (index, parent) in tree.iter().enumerate() {
        if let Some(parent) = parent {
            children[parent.0 as usize].push(Block(index as u32));
        }
    }
    children
}

/// Where each block's terminator goes, indexed by block.
fn successors_of(func: &Func) -> Vec<Vec<Block>> {
    func.blocks
        .iter()
        .map(|block| match &block.term {
            Some(Term::Jump { target, .. }) => vec![*target],
            Some(Term::Branch {
                then, otherwise, ..
            }) => vec![then.0, otherwise.0],
            _ => Vec::new(),
        })
        .collect()
}

/// The blocks that jump to each block, built in **one pass over the function**: the frontier needs
/// every block's predecessors, and asking per block was a scan of every block for every block - the
/// same quadratic `M158` found in the function count, one level down, with a `Vec` allocated per ask.
fn predecessors_of(func: &Func) -> Vec<Vec<Block>> {
    let mut into: Vec<Vec<Block>> = vec![Vec::new(); func.blocks.len()];
    for (index, block) in func.blocks.iter().enumerate() {
        let here = Block(index as u32);
        match &block.term {
            Some(Term::Jump { target, .. }) => into[target.0 as usize].push(here),
            Some(Term::Branch {
                then, otherwise, ..
            }) => {
                into[then.0 .0 as usize].push(here);
                into[otherwise.0 .0 as usize].push(here);
            }
            _ => {}
        }
    }
    into
}

/// How many loads and stores a function has: what a caller measures a pass by.
pub fn count_memory(func: &Func) -> usize {
    func.blocks
        .iter()
        .flat_map(|block| block.insts.iter())
        .filter(|inst| matches!(inst, Inst::Load { .. } | Inst::Store { .. }))
        .count()
}

/// The stack slots of the function.
/// Every slot's stores and loads, in instruction order, found in one pass over the function.
///
/// A store is keyed by block and the last write in a block wins - the order the scan below keeps,
/// which is the order the per-slot scan it replaced used. A load keeps its block, result and the
/// address it read, because the rename wants all three.
#[derive(Default)]
struct SlotUse {
    /// **One entry per block, not one per store**: a block that stores the same slot twice keeps the last value
    /// it wrote, which is what an edge needs. The *number* of stores is `stores_at` - and it was read as
    /// `stores.len()` once, which said "one store" for a block that stored twice (`M233`).
    stores: HashMap<Block, Value>,
    /// How many store instructions name this slot, block by block included.
    stores_at: usize,
    /// **Every value a store wrote**, in program order - `stores` keeps only the last one per block, which is all an
    /// edge needs and not enough for a location list (`M242`).
    stored: Vec<Value>,
    loads: Vec<(Block, Value, Value)>,
}

fn slot_uses(func: &Func, chains: &HashMap<Value, Value>) -> HashMap<Value, SlotUse> {
    let mut uses: HashMap<Value, SlotUse> = HashMap::new();
    for (index, block) in func.blocks.iter().enumerate() {
        let here = Block(index as u32);
        for inst in &block.insts {
            match inst {
                Inst::Store { address, value, .. } => {
                    if let Some(slot) = chains.get(address).copied() {
                        let use_of = uses.entry(slot).or_default();
                        use_of.stores.insert(here, *value);
                        use_of.stores_at += 1;
                        use_of.stored.push(*value);
                    }
                }
                Inst::Load {
                    result, address, ..
                } => {
                    if let Some(slot) = chains.get(address).copied() {
                        uses.entry(slot)
                            .or_default()
                            .loads
                            .push((here, *result, *address));
                    }
                }
                _ => {}
            }
        }
    }
    uses
}

fn slots_of(func: &Func) -> Vec<Value> {
    func.blocks
        .iter()
        .flat_map(|block| block.insts.iter())
        .filter_map(|inst| match inst {
            Inst::Slot { result, .. } => Some(*result),
            _ => None,
        })
        .collect()
}

/// The values something reads: the set a load must be in to be a read at all.
fn used_values(func: &Func) -> HashSet<Value> {
    let mut used: HashSet<Value> = HashSet::new();
    for block in &func.blocks {
        for inst in &block.insts {
            // **Walked, not collected**: `operands()` builds a `Vec` per instruction, and this loop
            // runs once per instruction of every function - 508 796 allocations in `sqlite3.c` alone,
            // the largest single item left in the pass's prologue (`M193`).
            inst.each_operand(|value| {
                used.insert(value);
            });
        }
        if let Some(term) = &block.term {
            used.extend(super::super::term_operands(term));
        }
    }
    used
}

/// For every value that is a slot's address or a bitcast chain from one: the slot it names.
fn address_chains(func: &Func) -> HashMap<Value, Value> {
    let mut chains: HashMap<Value, Value> = HashMap::new();
    for block in &func.blocks {
        for inst in &block.insts {
            match inst {
                Inst::Slot { result, .. } => {
                    chains.insert(*result, *result);
                }
                Inst::Convert {
                    op: ConvertOp::Bitcast,
                    result,
                    value,
                    ..
                } => {
                    if let Some(slot) = chains.get(value).copied() {
                        chains.insert(*result, slot);
                    }
                }
                _ => {}
            }
        }
    }
    chains
}

/// The slots whose address is used for anything but a load, a store, or the next bitcast.
fn escaping_slots(func: &Func, chains: &HashMap<Value, Value>) -> HashSet<Value> {
    let mut escaped: HashSet<Value> = HashSet::new();
    for block in &func.blocks {
        for inst in &block.insts {
            // Which operands of what may name a slot's address: a load's address, a store's
            // address (its first operand), or the bitcast that continues the chain. A store's
            // *value* is not one of them - `int *p; p = &literal;` puts the address where someone
            // else can read it.
            // The operand's **position** is what tells a store's address from its value, and the walk
            // visits in order, so the index is counted here rather than collected - one `Vec` per
            // instruction was 494 153 allocations in `sqlite3.c` (`M193`).
            let mut at = 0;
            inst.each_operand(|value| {
                let position = at;
                at += 1;
                let Some(slot) = chains.get(&value).copied() else {
                    return;
                };
                let fine = match inst {
                    Inst::Load { .. } => true,
                    Inst::Store { .. } => position == 0,
                    Inst::Convert { result, .. } => chains.get(result).copied() == Some(slot),
                    _ => false,
                };
                if !fine {
                    escaped.insert(slot);
                }
            });
        }
        // A block's *terminator* is a use too, and it is the one this check used to miss: a
        // conditional expression whose arm is a local's address - `int *p = c ? &x : 0;` - threads
        // that address through the join as a block argument. Promoting the slot deleted its `Slot`
        // instruction and left the argument naming a value nothing defined: miniz's zip writer is
        // written that way, and the verifier called the function invalid.
        for value in block.term.iter().flat_map(crate::cir::term_operands) {
            if let Some(slot) = chains.get(&value).copied() {
                escaped.insert(slot);
            }
        }
    }
    escaped
}

/// Put the plans into the function: parameters on blocks, arguments on edges, values in place of
/// loads, and the memory gone.
fn apply(func: &mut Func, chains: &HashMap<Value, Value>, plans: &[Plan]) -> usize {
    // The parameters first, in a fixed order (slot, then block), so every predecessor appends its
    // arguments in the same order the parameters were added.
    let mut minted: HashMap<(usize, Block), Value> = HashMap::new();
    for (position, plan) in plans.iter().enumerate() {
        let ty = plan.ty;
        let mut blocks: Vec<Block> = plan.phis.iter().copied().collect();
        blocks.sort();
        for block in blocks {
            let value = func.mint(ty, block);
            func.blocks[block.0 as usize].params.push(value);
            minted.insert((position, block), value);
        }
    }
    // Then the arguments, one per parameter, on every edge that enters the block.
    for index in 0..func.blocks.len() {
        let here = Block(index as u32);
        let Some(term) = func.blocks[index].term.take() else {
            continue;
        };
        let term = match term {
            Term::Jump { target, args, span } => {
                let args = feed(plans, &minted, here, target, args);
                Term::Jump { target, args, span }
            }
            Term::Branch {
                condition,
                then,
                otherwise,
                span,
            } => {
                let then = (then.0, feed(plans, &minted, here, then.0, then.1));
                let otherwise = (
                    otherwise.0,
                    feed(plans, &minted, here, otherwise.0, otherwise.1),
                );
                Term::Branch {
                    condition,
                    then,
                    otherwise,
                    span,
                }
            }
            other => other,
        };
        func.blocks[index].term = Some(term);
    }
    // Then the values in place of the loads, resolved transitively, and the memory removed.
    let mut final_map: HashMap<Value, Value> = HashMap::new();
    for (position, plan) in plans.iter().enumerate() {
        for (load, value) in &plan.replace {
            let resolved = resolve(plans, &minted, *value, position);
            final_map.insert(*load, resolved);
        }
    }
    func.rewrite_values(&mut |value| final_map.get(&value).copied().unwrap_or(value));
    let promoted: HashSet<Value> = plans.iter().map(|plan| plan.slot).collect();
    for block in &mut func.blocks {
        block.insts.retain(|inst| match inst {
            // A load of a promoted slot goes whether its value was used (replaced) or not (dead):
            // the second kind is what the front end emits to evaluate an assignment's target, and
            // its address is about to stop existing.
            Inst::Load { address, .. } => chains
                .get(address)
                .is_none_or(|slot| !promoted.contains(slot)),
            Inst::Store { address, .. } => chains
                .get(address)
                .is_none_or(|slot| !promoted.contains(slot)),
            Inst::Slot { result, .. } => !promoted.contains(result),
            Inst::Convert { result, .. } => chains
                .get(result)
                .is_none_or(|slot| !promoted.contains(slot)),
            _ => true,
        });
    }
    plans.len()
}

/// The arguments an edge into `target` adds to a terminator's list, in parameter order.
fn feed(
    plans: &[Plan],
    minted: &HashMap<(usize, Block), Value>,
    predecessor: Block,
    target: Block,
    mut args: Vec<Value>,
) -> Vec<Value> {
    for (position, plan) in plans.iter().enumerate() {
        if !plan.phis.contains(&target) {
            continue;
        }
        let Some(current) = plan.incoming.get(&(predecessor, target)).copied() else {
            // The fixpoint promised every edge a value; a missing one leaves the argument out and
            // the verifier says so, which is the shape a compiler bug should take.
            continue;
        };
        args.push(resolve(plans, minted, current, position));
    }
    args
}

/// What a `Current` finally is: a computed value, with replaced loads followed to the end, or the
/// parameter of the block that owns it.
fn resolve(
    plans: &[Plan],
    minted: &HashMap<(usize, Block), Value>,
    current: Current,
    owner: usize,
) -> Value {
    match current {
        Current::Phi(block) => minted[&(owner, block)],
        Current::Value(mut value) => {
            let mut steps = 0;
            loop {
                // A value can be another slot's load result - `int y = x;` - and that load's
                // replacement belongs to *its* plan, including the parameter it may name.
                let Some(position) = plans
                    .iter()
                    .position(|plan| plan.replace.contains_key(&value))
                else {
                    return value;
                };
                match plans[position].replace[&value] {
                    Current::Phi(block) => return minted[&(position, block)],
                    Current::Value(next) => value = next,
                }
                steps += 1;
                if steps > 64 {
                    return value; // not a DAG: stop following rather than loop
                }
            }
        }
    }
}
