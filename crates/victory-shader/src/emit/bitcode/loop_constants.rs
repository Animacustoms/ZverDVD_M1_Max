//! `Options::loop_constants` (mac, `VICTORY_LOOP_CONSTANTS`): the constants a
//! compute program reads inside its loops are read once a thread group.
//!
//! The console's `s_buffer_load` reads a constant once a wave, through the
//! scalar cache; translated, each is a raw buffer read of every lane. Apple's
//! compiler takes such a read out of a loop by itself where its address is
//! known before the threads start, unless something stands in the way: a read
//! of a texture the program writes (the converter fences it), a group
//! barrier, a store to a buffer (which it must take to be the same one), or
//! more of them than fit its shared registers. The translation of the
//! volumetric light's gather (8bbcbda6008eaa37) reads 170 times in its main
//! loop and has the first and the last of these.
//!
//! So the module is given a prologue: the group's first thread reads them all
//! and puts them into group-shared memory, the group waits, and the loops
//! read them from there. No register holds one across the loop, and nothing
//! about a texture or a buffer makes the compiler read them again.
//!
//! What is taken: a read of a buffer through a shader resource view whose
//! handle and address come from the root constants, numbers and other such
//! reads alone (the same for every thread of the dispatch), in a block of a
//! loop. A read through an unordered view is left: the program may write
//! there. What a program writes through another view of the same memory while
//! it runs, the console's scalar cache does not show it either.
//!
//! A read now happens though the branch around it is not taken. Outside its
//! view it gives 0 as before, which needs the converter's bounds checks: not
//! for a program built without them (the caller's to see to).

use super::{Attr, Cast, Const, Module, Op, Term, TypeDef, V, for_each_operand, pred, successors};

/// The reads inside loops a program must have.
pub(crate) const MIN_READS: usize = 20;
/// The most dwords shared, and the group's shared memory in all (D3D12's and
/// Metal's 32 KiB).
const MAX_WORDS: usize = 1024;
const GROUP_BYTES: usize = 32 << 10;
/// With more dwords than this the compiler does not keep them by itself.
const MANY_WORDS: usize = 256;

/// What [`Module::share_loop_constants`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shared {
    /// Reads in loops, and those made in the prologue for them.
    pub reads: usize,
    pub made: usize,
    pub words: usize,
}

/// A read for the prologue: the instruction it is a copy of, and the slot of
/// each of its fields that is read (the first of its slots, by field).
struct Read {
    of: u32,
    slots: [Option<u32>; 4],
}

impl Module {
    /// The `dx.op` name of the call `i`, without the prefix.
    fn op_name(&self, i: u32) -> Option<&str> {
        match &self.insts[i as usize].op {
            Op::Call(f, _) => self.funcs[*f as usize].name.strip_prefix("dx.op."),
            _ => None,
        }
    }

    /// Whether handle `h` is an unordered view's (`None`: it is no annotated
    /// handle).
    fn unordered(&self, h: V) -> Option<bool> {
        let V::Inst(i) = h else { return None };
        if self.op_name(i) != Some("annotateHandle") {
            return None;
        }
        let Op::Call(_, args) = &self.insts[i as usize].op else { return None };
        let V::Const(props) = *args.get(2)? else { return None };
        match &self.consts[props as usize].1 {
            Const::Aggregate(fields) => match self.consts[*fields.first()? as usize].1 {
                Const::Int(x) => Some(x & 0x1000 != 0),
                _ => None,
            },
            _ => None,
        }
    }

    /// The blocks reached from the entry in an order in which a block comes
    /// after every block that dominates it.
    fn forward(&self) -> Vec<usize> {
        let mut seen = vec![false; self.blocks.len()];
        let (mut post, mut stack) = (Vec::new(), vec![(0usize, 0usize)]);
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match successors(self.term(b)).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        post
    }

    /// Per block, whether it can be reached from itself.
    fn in_loops(&self, forward: &[usize]) -> Vec<bool> {
        let n = self.blocks.len();
        let mut preds = vec![Vec::new(); n];
        for &b in forward {
            for &s in successors(self.term(b)).iter() {
                preds[s].push(b);
            }
        }
        // Strongly connected components (Kosaraju's: the second search goes
        // against the edges, in the first one's reverse postorder).
        let (mut done, mut inside) = (vec![false; n], vec![false; n]);
        for &root in forward {
            if done[root] {
                continue;
            }
            done[root] = true;
            let (mut part, mut next) = (vec![root], 0);
            while let Some(&b) = part.get(next) {
                next += 1;
                for &p in &preds[b] {
                    if !std::mem::replace(&mut done[p], true) {
                        part.push(p);
                    }
                }
            }
            let alone = part.len() == 1 && !preds[root].contains(&root);
            part.iter().for_each(|&b| inside[b] = !alone);
        }
        inside
    }

    /// Per instruction, whether its value is the same for every thread of the
    /// dispatch and needs nothing but the root constants and buffers read
    /// through shader resource views.
    fn known_before_threads(&self, forward: &[usize]) -> Vec<bool> {
        let mut known = vec![false; self.insts.len()];
        for &b in forward {
            for &i in &self.blocks[b].body {
                let op = &self.insts[i as usize].op;
                let kind = match op {
                    Op::Bin(..) | Op::Cast(..) | Op::Cmp(..) | Op::Select(..) | Op::Extract(..) => true,
                    Op::Call(_, args) => match self.op_name(i) {
                        Some("createHandleFromBinding" | "createHandleFromHeap" | "annotateHandle") => true,
                        Some(name) => {
                            let stem = name.split('.').next().unwrap_or(name);
                            matches!(stem, "cbufferLoadLegacy" | "unary" | "binary" | "tertiary" | "unaryBits")
                                || matches!(stem, "rawBufferLoad" | "bufferLoad") && args.get(1).is_some_and(|&h| self.unordered(h) == Some(false))
                        }
                        None => false,
                    },
                    _ => false,
                };
                let mut all = kind;
                for_each_operand(op, |v| {
                    all &= match v {
                        V::Inst(o) => known[o as usize],
                        V::Const(_) | V::Func(_) => true,
                        V::Global(_) => false,
                    }
                });
                known[i as usize] = all;
            }
        }
        known
    }

    /// Whether something keeps the compiler from taking constants out of
    /// loops by itself (the module notes), `words` of them.
    fn constants_are_read_again(&self, forward: &[usize], words: usize) -> bool {
        if words > MANY_WORDS {
            return true;
        }
        let (mut reads_own, mut writes_texture) = (false, false);
        for &i in forward.iter().flat_map(|&b| &self.blocks[b].body) {
            let Some(name) = self.op_name(i) else { continue };
            let Op::Call(_, args) = &self.insts[i as usize].op else { continue };
            match name.split('.').next().unwrap_or(name) {
                "barrier" if args.get(1).and_then(|&m| self.int_value(m)).is_some_and(|m| m & 1 != 0) => return true,
                "bufferStore" | "rawBufferStore" | "atomicBinOp" | "atomicCompareExchange" => return true,
                "textureStore" => writes_texture = true,
                "textureLoad" => reads_own |= args.get(1).is_some_and(|&h| self.unordered(h) != Some(false)),
                _ => {}
            }
        }
        reads_own && writes_texture
    }

    /// The bytes of group-shared memory declared.
    fn group_bytes(&self) -> usize {
        fn size(m: &Module, t: super::Ty) -> usize {
            match &m.types[t.0 as usize] {
                TypeDef::Int(bits) => *bits as usize / 8,
                TypeDef::Float => 4,
                TypeDef::Array(n, of) => *n as usize * size(m, *of),
                // (None is declared of another.)
                _ => GROUP_BYTES,
            }
        }
        self.globals.iter().filter(|g| g.space == 3).map(|g| size(self, g.ty)).sum()
    }

    /// Gives a compute program's module the prologue (the module notes);
    /// `None`, and the module as it was, where there is nothing to gain.
    pub(crate) fn share_loop_constants(&mut self) -> Option<Shared> {
        if self.blocks.is_empty() {
            return None;
        }
        let forward = self.forward();
        let inside = self.in_loops(&forward);
        let known = self.known_before_threads(&forward);
        let live = self.live();
        let is_read = |m: &Module, i: u32| {
            live[i as usize] && matches!(m.op_name(i), Some("rawBufferLoad.f32" | "rawBufferLoad.i32" | "bufferLoad.f32" | "bufferLoad.i32"))
        };
        // The reads in loops; those something takes whole, or more than the
        // four fields of, stay.
        let mut taken = vec![false; self.insts.len()];
        for &b in forward.iter().filter(|&&b| inside[b]) {
            for &i in &self.blocks[b].body {
                taken[i as usize] = known[i as usize] && is_read(self, i);
            }
        }
        let mut fields: Vec<[bool; 4]> = vec![[false; 4]; self.insts.len()];
        for &i in forward.iter().flat_map(|&b| self.blocks[b].phis.iter().chain(&self.blocks[b].body)).filter(|&&i| live[i as usize]) {
            match self.insts[i as usize].op {
                Op::Extract(V::Inst(of), field) if field < 4 => fields[of as usize][field as usize] = true,
                ref op => for_each_operand(op, |v| {
                    if let V::Inst(of) = v {
                        taken[of as usize] = false;
                    }
                }),
            }
        }
        let body: Vec<u32> = forward.iter().flat_map(|&b| self.blocks[b].body.iter().copied()).collect();
        let reads = body.iter().filter(|&&i| taken[i as usize] && fields[i as usize].contains(&true)).count();
        if reads < MIN_READS {
            return None;
        }
        // One copy of reads that are the same, with every field one of them
        // needs; in the program's order, as many as fit.
        let room = MAX_WORDS.min(GROUP_BYTES.saturating_sub(self.group_bytes()) / 4);
        let mut copies: Vec<Read> = Vec::new();
        let mut copy_of: Vec<Option<usize>> = vec![None; self.insts.len()];
        let mut same: std::collections::HashMap<(u32, Vec<V>), usize> = std::collections::HashMap::new();
        let mut words = 0usize;
        for &i in body.iter().filter(|&&i| taken[i as usize] && fields[i as usize].contains(&true)) {
            let Op::Call(f, args) = &self.insts[i as usize].op else { continue };
            let key = (*f, args.clone());
            let have = same.get(&key).copied();
            let slots = have.map_or([None; 4], |c| copies[c].slots);
            let more = (0..4).filter(|&k| fields[i as usize][k] && slots[k].is_none()).count();
            if words + more > room {
                continue;
            }
            let c = have.unwrap_or_else(|| {
                copies.push(Read { of: i, slots: [None; 4] });
                same.insert(key, copies.len() - 1);
                copies.len() - 1
            });
            for k in (0..4).filter(|&k| fields[i as usize][k]) {
                if copies[c].slots[k].is_none() {
                    copies[c].slots[k] = Some(words as u32);
                    words += 1;
                }
            }
            copy_of[i as usize] = Some(c);
        }
        if !self.constants_are_read_again(&forward, words) {
            return None;
        }

        // What the copies need, copied too, in the program's order.
        let mut needed = vec![false; self.insts.len()];
        let mut work: Vec<u32> = copies.iter().map(|c| c.of).collect();
        while let Some(i) = work.pop() {
            if !std::mem::replace(&mut needed[i as usize], true) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Inst(o) = v {
                        work.push(o);
                    }
                });
            }
        }
        let first_copy: std::collections::HashMap<u32, usize> = copies.iter().enumerate().map(|(c, r)| (r.of, c)).collect();

        // The entry's code goes on in a block of its own, behind the prologue:
        // the first thread reads, and all wait for it.
        let (i32t, void) = (self.int(32), self.void());
        let arr = self.array(words as u32, i32t);
        let shared = self.global("loop_constants", arr, 3);
        let old_entry = std::mem::take(&mut self.blocks[0]);
        let go_on = self.new_block();
        self.blocks[go_on] = old_entry;
        for b in 0..self.blocks.len() {
            match &mut self.blocks[b].term {
                Some(Term::Br(t)) if *t == 0 => *t = go_on,
                Some(Term::CondBr(_, t, f)) => [t, f].into_iter().filter(|t| **t == 0).for_each(|t| *t = go_on),
                _ => {}
            }
        }
        for inst in &mut self.insts {
            if let Op::Phi(incoming) = &mut inst.op {
                incoming.iter_mut().filter(|(_, from)| *from == 0).for_each(|(_, from)| *from = go_on);
            }
        }
        let (fill, wait) = (self.new_block(), self.new_block());
        let of_thread = self.func_ty(i32t, vec![i32t]);
        let flat = self.function("dx.op.flattenedThreadIdInGroup.i32", of_thread, Some(Attr::ReadNone), false);
        let code = self.i32(96);
        let thread = self.call(0, flat, vec![code]);
        let zero = self.i32(0);
        let first = self.cmp(0, pred::EQ, thread, zero);
        self.terminate(0, Term::CondBr(first, fill, wait));
        let mut made: Vec<Option<V>> = vec![None; needed.len()];
        for &i in body.iter().filter(|&&i| needed[i as usize]) {
            let mut inst = self.insts[i as usize].clone();
            super::opt::map_operands(&mut inst.op, |v| match v {
                V::Inst(o) => made[o as usize].expect("made before what reads it"),
                v => v,
            });
            let copy = self.push(fill, inst.ty, inst.op);
            made[i as usize] = Some(copy);
            let Some(&c) = first_copy.get(&i) else { continue };
            for k in 0..4 {
                let Some(slot) = copies[c].slots[k] else { continue };
                let value = self.extract(fill, copy, k as u32);
                let value = if self.type_of(value) == i32t { value } else { self.cast(fill, Cast::Bitcast, value, i32t) };
                let slot = self.i32(slot);
                let at = self.element(fill, shared, slot);
                self.store(fill, at, value);
            }
        }
        self.terminate(fill, Term::Br(wait));
        let takes_mode = self.func_ty(void, vec![i32t, i32t]);
        let barrier = self.function("dx.op.barrier", takes_mode, Some(Attr::NoDuplicate), false);
        // Thread-group sync with a fence of the group-shared memory.
        let (code, mode) = (self.i32(80), self.i32(1 | 8));
        self.call(wait, barrier, vec![code, mode]);
        self.terminate(wait, Term::Br(go_on));

        // The loops' fields come from there: a field is the bits of its slot.
        for b in forward.iter().map(|&b| if b == 0 { go_on } else { b }) {
            let body = std::mem::take(&mut self.blocks[b].body);
            for i in body {
                if let Op::Extract(V::Inst(of), field) = self.insts[i as usize].op
                    && let Some(c) = copy_of[of as usize]
                    && let Some(slot) = copies[c].slots[field as usize & 3]
                {
                    let slot = self.i32(slot);
                    let at = self.element(b, shared, slot);
                    if self.insts[i as usize].ty == i32t {
                        self.insts[i as usize].op = Op::Load(at);
                    } else {
                        let bits = self.load(b, at);
                        self.insts[i as usize].op = Op::Cast(Cast::Bitcast, bits);
                    }
                }
                self.blocks[b].body.push(i);
            }
        }
        Some(Shared { reads, made: copies.len(), words })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Module, Rmw, Ty};
    use super::*;

    /// A compute module: a handle to buffer view `index` of the heap (an
    /// unordered one with `unordered`), and a loop of one block that reads
    /// `reads` dwords of it, one at an address the loop counts up, and adds
    /// them up into group memory.
    fn looped(reads: u32, unordered: bool, counted: bool) -> (Module, usize) {
        let mut m = Module::default();
        let (i32t, i1, i8t, void) = (m.int(32), m.int(1), m.int(8), m.void());
        let bytes = m.ptr(i8t);
        let handle = m.named_struct("dx.types.Handle", vec![bytes]);
        let props = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let ret = m.named_struct("dx.types.ResRet.i32", vec![i32t; 5]);
        let (from_heap, annotate, load) = (
            m.func_ty(handle, vec![i32t, i32t, i1, i1]),
            m.func_ty(handle, vec![i32t, handle, props]),
            m.func_ty(ret, vec![i32t, handle, i32t, i32t, i8t, i32t]),
        );
        let from_heap = m.function("dx.op.createHandleFromHeap", from_heap, Some(Attr::ReadNone), false);
        let annotate = m.function("dx.op.annotateHandle", annotate, Some(Attr::ReadNone), false);
        let load = m.function("dx.op.rawBufferLoad.i32", load, Some(Attr::ReadOnly), false);
        let _ = void;
        let (entry, head, out) = (m.new_block(), m.new_block(), m.new_block());
        let (zero, one, no) = (m.i32(0), m.i32(1), m.bool(false));
        let (code, index) = (m.i32(218), m.i32(7));
        let h = m.call(entry, from_heap, vec![code, index, no, no]);
        let kind = m.i32(if unordered { 11 | 0x1000 } else { 11 });
        let p = m.aggregate(props, &[kind, zero]);
        let code = m.i32(216);
        let h = m.call(entry, annotate, vec![code, h, p]);
        let sum = m.global("sum", i32t, 3);
        m.terminate(entry, Term::Br(head));
        let at = m.phi(head, i32t);
        let (code, all, align, nothing) = (m.i32(139), m.i8(1), m.i32(4), m.undef(i32t));
        for k in 0..reads {
            let byte = m.i32(4 * k);
            let byte = if counted && k == 0 { at } else { byte };
            let r = m.call(head, load, vec![code, h, byte, nothing, all, align]);
            let v = m.extract(head, r, 0);
            m.atomic(head, Rmw::Add, sum, v);
        }
        let next = m.bin(head, super::super::Bin::Add, at, one);
        m.set_phi(at, vec![(zero, entry), (next, head)]);
        let end = m.i32(5);
        let more = m.cmp(head, pred::IULT, next, end);
        m.terminate(head, Term::CondBr(more, head, out));
        m.terminate(out, Term::Ret);
        let _: Ty = i32t;
        (m, head)
    }

    /// A group barrier in the program's last block: what makes the compiler
    /// read again.
    fn with_barrier(mut m: Module) -> Module {
        let (i32t, void) = (m.int(32), m.void());
        let ty = m.func_ty(void, vec![i32t, i32t]);
        let f = m.function("dx.op.barrier", ty, Some(Attr::NoDuplicate), false);
        let (code, mode) = (m.i32(80), m.i32(9));
        m.call(2, f, vec![code, mode]);
        m
    }

    #[test]
    fn reads_are_shared_where_there_are_enough_and_the_compiler_would_not() {
        let mut m = with_barrier(looped(25, false, false).0);
        assert_eq!(m.share_loop_constants(), Some(Shared { reads: 25, made: 25, words: 25 }));
        assert_eq!(m.written_calls("dx.op.rawBufferLoad.i32"), 25, "in the prologue, and no longer in the loop");
        assert!(m.written_call_blocks("dx.op.rawBufferLoad.i32").iter().all(|&b| b == 4), "by the first thread");
        assert_eq!(m.written_calls("dx.op.barrier"), 2);
        m.write();
        // The compiler does it by itself; too few of them; what the program may write.
        assert_eq!(looped(25, false, false).0.share_loop_constants(), None);
        assert_eq!(with_barrier(looped(19, false, false).0).share_loop_constants(), None);
        assert_eq!(with_barrier(looped(25, true, false).0).share_loop_constants(), None);
        // More than the compiler keeps: without a barrier too.
        assert_eq!(looped(300, false, false).0.share_loop_constants(), Some(Shared { reads: 300, made: 300, words: 300 }));
    }

    #[test]
    fn a_read_at_an_address_of_the_loops_stays_in_it() {
        let mut m = with_barrier(looped(25, false, true).0);
        assert_eq!(m.share_loop_constants(), Some(Shared { reads: 24, made: 24, words: 24 }));
        let blocks = m.written_call_blocks("dx.op.rawBufferLoad.i32");
        assert_eq!((blocks.iter().filter(|&&b| b == 1).count(), blocks.len()), (1, 25));
    }

    #[test]
    fn no_more_is_shared_than_fits() {
        let mut m = looped(1500, false, false).0;
        assert_eq!(m.share_loop_constants(), Some(Shared { reads: 1500, made: MAX_WORDS, words: MAX_WORDS }));
        assert_eq!(m.written_calls("dx.op.rawBufferLoad.i32"), 1500, "the rest stay in the loop");
        // A program that has most of the group's memory itself.
        let mut m = looped(40, false, false).0;
        let i32t = m.int(32);
        let most = m.array(8192 - 30, i32t);
        m.global("lds", most, 3);
        let mut m = with_barrier(m);
        let shared = m.share_loop_constants().expect("some");
        assert_eq!(shared.words, 29, "the sum's dword, its own and these are 32 KiB");
    }
}
