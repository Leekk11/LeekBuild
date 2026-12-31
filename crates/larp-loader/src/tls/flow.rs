//! Conservative control flow for one RUNTIME_FUNCTION. No recursion on title
//! input. Track individual flag bits and canonical 64-bit registers together.

use iced_x86::{
    FlowControl as Flow, Instruction, InstructionInfoFactory, Mnemonic, OpAccess, Register,
};

pub(super) fn bit(reg: Register) -> u32 {
    if reg.is_gpr() {
        1 << reg.full_register().number()
    } else {
        0
    }
}

const VOLATILE: u32 = 0x0f07; // Win64 RAX, RCX, RDX, R8..R11
const FLAGS: u32 = 16;

pub(super) fn flags(ins: &Instruction) -> u32 {
    ins.rflags_modified() << FLAGS
}

#[derive(Clone, Copy, Default)]
struct Node {
    target: Option<usize>,
    incoming: u8,
    // An external branch, address taken, or a second possible entry point.
    root: bool,
    reads: u32,
    writes: u32,
}

pub(super) struct Graph<'a> {
    pub ins: &'a [Instruction],
    nodes: Vec<Node>,
    seen: Vec<u32>,
    stack: Vec<(usize, u32)>,
}

impl<'a> Graph<'a> {
    /// Reject *the entire function* on an indirect jump, an instruction split
    /// by a branch, or an unmodelled transfer. Never follow a jump table.
    pub fn new(
        ins: &'a [Instruction],
        factory: &mut InstructionInfoFactory,
        external: impl Fn(u32) -> bool,
    ) -> Option<Self> {
        let start = ins.first()?.ip();
        let end = ins.last()?.next_ip();
        let mut nodes = vec![Node::default(); ins.len()];
        for (i, op) in ins.iter().enumerate() {
            if op.is_invalid() || (i > 0 && ins[i - 1].next_ip() != op.ip()) {
                return None;
            }
            match op.flow_control() {
                Flow::ConditionalBranch | Flow::UnconditionalBranch | Flow::Call => {
                    let ip = op.near_branch_target();
                    if (start..end).contains(&ip) {
                        let to = ins.binary_search_by_key(&ip, Instruction::ip).ok()?;
                        nodes[i].target = Some(to);
                        nodes[to].incoming = nodes[to].incoming.saturating_add(1);
                        nodes[to].root |= op.flow_control() == Flow::Call;
                    }
                }
                Flow::Next
                | Flow::IndirectCall
                | Flow::Return
                | Flow::Interrupt
                | Flow::Exception => {}
                _ => return None,
            }
            nodes[i].root |= external(op.ip32());
            // An externally taken address within an instruction could
            // start a different decode stream. It cannot be modelled.
            if (op.ip32() + 1..op.next_ip32()).any(&external) {
                return None;
            }
            let node = &mut nodes[i];
            node.reads = op.rflags_read() << FLAGS;
            // In particular a variable shift by zero preserves flags. Only
            // count instructions known to write flags unconditionally.
            if matches!(
                op.mnemonic(),
                Mnemonic::Cmp
                    | Mnemonic::Test
                    | Mnemonic::Add
                    | Mnemonic::Sub
                    | Mnemonic::Xor
                    | Mnemonic::Or
                    | Mnemonic::And
                    | Mnemonic::Inc
                    | Mnemonic::Dec
                    | Mnemonic::Neg
                    | Mnemonic::Clc
                    | Mnemonic::Stc
            ) {
                node.writes =
                    (op.rflags_written() | op.rflags_set() | op.rflags_cleared()) << FLAGS;
            }
            for used in factory.info(op).used_registers() {
                let reg = used.register();
                match used.access() {
                    OpAccess::Read
                    | OpAccess::CondRead
                    | OpAccess::ReadWrite
                    | OpAccess::ReadCondWrite => node.reads |= bit(reg),
                    OpAccess::Write if reg.is_gpr32() || reg.is_gpr64() => node.writes |= bit(reg),
                    // Neither a partial nor a conditional write kills a value.
                    _ => {}
                }
            }
        }
        nodes[0].root = true;
        Some(Self {
            ins,
            nodes,
            seen: vec![0; ins.len()],
            stack: Vec::new(),
        })
    }

    pub fn target(&self, i: usize) -> Option<usize> {
        self.nodes[i].target
    }

    /// The only incoming jump permitted inside a slide is the JNE erased
    /// by that same edit. Even one more edge to the same address vetoes it.
    pub fn interior(&self, start: usize, end: usize, erased: Option<usize>) -> bool {
        (start + 1..end).any(|i| {
            let n = self.nodes[i];
            n.root || n.incoming > u8::from(erased == Some(i))
        })
    }

    pub fn touches(&self, i: usize, regs: u32) -> bool {
        let n = self.nodes[i];
        (n.reads | n.writes) & regs != 0
    }

    /// Mark paths that can reach an instruction before dynamic initialization.
    /// A first guard must survive on threads that predate process attachment.
    /// Its successful edge and a return from the exact initializer both prove
    /// readiness. A cold branch may itself be the target of another guard.
    pub fn cold_paths(&self, init: u32, hot_edges: &[bool]) -> Vec<bool> {
        let mut reached = vec![[false; 2]; self.ins.len()];
        let mut work: Vec<_> = (0..self.ins.len())
            .filter(|&i| self.nodes[i].root)
            .map(|i| (i, false))
            .collect();
        while let Some((i, ready)) = work.pop() {
            if i >= reached.len() || std::mem::replace(&mut reached[i][usize::from(ready)], true) {
                continue;
            }
            let op = &self.ins[i];
            match op.flow_control() {
                Flow::Next | Flow::IndirectCall => work.push((i + 1, ready)),
                Flow::Call => {
                    work.push((i + 1, ready || op.near_branch_target() == u64::from(init)))
                }
                Flow::ConditionalBranch | Flow::UnconditionalBranch => {
                    if let Some(to) = self.target(i) {
                        work.push((
                            to,
                            ready || (hot_edges[i] && op.mnemonic() == Mnemonic::Jne),
                        ));
                    }
                    if op.flow_control() == Flow::ConditionalBranch {
                        work.push((
                            i + 1,
                            ready || (hot_edges[i] && op.mnemonic() == Mnemonic::Je),
                        ));
                    }
                }
                _ => {}
            }
        }
        reached
            .into_iter()
            .map(|[cold, warm]| cold || !warm)
            .collect()
    }

    /// Every path must overwrite a value *before* its first use. Merge the
    /// still-live masks at a join, revisiting a loop for newly arriving bits.
    /// Unknown successors or calls can consume any outstanding value.
    pub fn dead(&mut self, from: usize, mask: u32, init: u32) -> bool {
        if mask & 0xffff & !VOLATILE != 0 {
            return false;
        }
        if mask == 0 {
            return true;
        }
        self.stack.clear();
        self.seen.fill(0);
        self.stack.push((from, mask));
        while let Some((i, pending)) = self.stack.pop() {
            let Some(node) = self.nodes.get(i) else {
                return false;
            };
            let mask = pending & !self.seen[i];
            if mask == 0 {
                continue;
            }
            self.seen[i] |= mask;
            if node.reads & mask != 0 {
                return false;
            }
            let mask = mask & !node.writes;
            if mask == 0 {
                continue;
            }
            let op = &self.ins[i];
            match op.flow_control() {
                Flow::Next => self.stack.push((i + 1, mask)),
                Flow::ConditionalBranch | Flow::UnconditionalBranch => {
                    let Some(target) = node.target else {
                        return false;
                    };
                    self.stack.push((target, mask));
                    if op.flow_control() == Flow::ConditionalBranch {
                        self.stack.push((i + 1, mask));
                    }
                }
                // Only RAX can carry an integer result across a Win64 RET.
                Flow::Return
                    if op.mnemonic() == Mnemonic::Ret && mask & bit(Register::RAX) == 0 => {}
                // The verified argument-less initializer establishes its own
                // arguments and flags. Never infer this for a general call.
                Flow::Call if op.near_branch_target() == u64::from(init) => {
                    self.stack.push((i + 1, mask));
                }
                _ => return false,
            }
        }
        true
    }
}
