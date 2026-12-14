use core::mem::offset_of;

use cranelift_codegen::ir::{
    AbiParam, InstBuilder, MemFlagsData, Signature, Value,
    condcodes::IntCC,
    types::{I8, I32, I64},
};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::FunctionBuilder;

use super::{CodeBlock, ExecutionResult, Runtime, memory};
use crate::machine::cpu::{Cpu, Instruction, PendingLoad};

const TRUSTED: MemFlagsData = MemFlagsData::trusted();
const PC: i32 = offset_of!(Cpu, pc) as i32;
const HI: i32 = offset_of!(Cpu, hi) as i32;
const LO: i32 = offset_of!(Cpu, lo) as i32;
const PENDING: i32 = offset_of!(Cpu, pending_load) as i32;

fn gpr(reg: u8) -> i32 {
    (offset_of!(Cpu, gpr) + usize::from(reg) * size_of::<u32>()) as i32
}

struct Emitter<'a, 'b> {
    b: &'a mut FunctionBuilder<'b>,
    cpu: Value,
    bus: Value,
    runtime: Value,
    start: Value,
    target: Option<Value>,
    loaded: Option<u8>,
    cycles: i64,
    host: CallConv,
}

pub(super) fn block(b: &mut FunctionBuilder<'_>, block: &CodeBlock, host: CallConv) -> Option<()> {
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let [cpu, bus, runtime] = *b.block_params(entry) else {
        unreachable!()
    };
    let start = b.ins().load(I32, TRUSTED, cpu, PC);
    let mut emit = Emitter {
        b,
        cpu,
        bus,
        runtime,
        start,
        target: None,
        loaded: None,
        cycles: 0,
        host,
    };
    for (i, op) in block.ops.iter().enumerate() {
        let ins = (*op).ok()?;
        // Never omit a delay slot, including at the decoder limit.
        if ins.has_branch_delay() && i + 2 != block.ops.len() {
            return None;
        }
        emit.cycles += 1;
        emit.instruction(ins, i as i64 * 4)?;
    }
    let next = emit
        .target
        .unwrap_or_else(|| emit.b.ins().iadd_imm_s(start, block.ops.len() as i64 * 4));
    emit.b.ins().store(TRUSTED, next, cpu, PC);
    let elapsed = emit.charge_cycles();
    emit.link(elapsed);
    Some(())
}

impl Emitter<'_, '_> {
    fn read(&mut self, reg: u8) -> Value {
        if reg == 0 {
            self.b.ins().iconst(I32, 0)
        } else {
            self.b.ins().load(I32, TRUSTED, self.cpu, gpr(reg))
        }
    }

    fn charge_cycles(&mut self) -> Value {
        let ptr = self.b.func.signature.params[0].value_type;
        let result = self.b.ins().load(
            ptr,
            TRUSTED,
            self.runtime,
            offset_of!(Runtime, result) as i32,
        );
        let offset = offset_of!(ExecutionResult, cycles_elapsed) as i32;
        let old = self.b.ins().load(I64, TRUSTED, result, offset);
        let ticks = self.b.ins().iconst(I64, self.cycles);
        let (sum, carry) = self.b.ins().uadd_overflow(old, ticks);
        let max = self.b.ins().iconst(I64, -1);
        let new = self.b.ins().select(carry, max, sum);
        self.b.ins().store(TRUSTED, new, result, offset);
        new
    }

    fn link(&mut self, elapsed: Value) {
        let b = &mut self.b;
        let check = b.create_block();
        let jump = b.create_block();
        let done = b.create_block();
        let limit = b.ins().load(
            I64,
            TRUSTED,
            self.runtime,
            offset_of!(Runtime, limit) as i32,
        );
        let remaining = b.ins().icmp(IntCC::UnsignedLessThan, elapsed, limit);
        b.ins().brif(remaining, check, &[], done, &[]);

        b.switch_to_block(check);
        let ptr = b.func.signature.params[0].value_type;
        let args = [self.cpu, self.bus, self.runtime];
        let mut host = Signature::new(self.host);
        host.params.extend([AbiParam::new(ptr); 3]);
        host.returns.push(AbiParam::new(ptr));
        let sig = b.import_signature(host);
        let resolve = b.ins().iconst(ptr, super::next_block as *const () as i64);
        let call = b.ins().call_indirect(sig, resolve, &args);
        let entry = b.inst_results(call)[0];
        b.ins().brif(entry, jump, &[], done, &[]);

        b.switch_to_block(jump);
        let tail = b.import_signature(b.func.signature.clone());
        b.ins().return_call_indirect(tail, entry, &args);
        b.switch_to_block(done);
        b.ins().return_(&[]);
    }

    // Read operands first. A write to the same GPR overrides the delayed load.
    fn retire(&mut self, write: Option<(u8, Value)>) {
        if let Some(reg) = self.loaded.take() {
            let value = PENDING + offset_of!(PendingLoad, value) as i32;
            let dest = PENDING + offset_of!(PendingLoad, dest) as i32;
            if reg != 0 && !matches!(write, Some((rd, _)) if rd == reg) {
                let v = self.b.ins().load(I32, TRUSTED, self.cpu, value);
                self.b.ins().store(TRUSTED, v, self.cpu, gpr(reg));
            }
            let zero = self.b.ins().iconst(I32, 0);
            let byte = self.b.ins().iconst(I8, 0);
            self.b.ins().store(TRUSTED, zero, self.cpu, value);
            self.b.ins().store(TRUSTED, byte, self.cpu, dest);
        }
        if let Some((rd, v)) = write
            && rd != 0
        {
            self.b.ins().store(TRUSTED, v, self.cpu, gpr(rd));
        }
    }

    fn instruction(&mut self, ins: Instruction, offset: i64) -> Option<()> {
        use Instruction::*;
        let write = match ins {
            Addu { rs, rt, rd }
            | Subu { rs, rt, rd }
            | And { rs, rt, rd }
            | Or { rs, rt, rd }
            | Xor { rs, rt, rd }
            | Nor { rs, rt, rd }
            | Slt { rs, rt, rd }
            | Sltu { rs, rt, rd }
            | Sllv { rs, rt, rd }
            | Srlv { rs, rt, rd }
            | Srav { rs, rt, rd } => {
                let a = self.read(rs);
                let b = self.read(rt);
                let result = match ins {
                    Addu { .. } => self.b.ins().iadd(a, b),
                    Subu { .. } => self.b.ins().isub(a, b),
                    And { .. } => self.b.ins().band(a, b),
                    Or { .. } => self.b.ins().bor(a, b),
                    Xor { .. } => self.b.ins().bxor(a, b),
                    Nor { .. } => {
                        let or = self.b.ins().bor(a, b);
                        self.b.ins().bnot(or)
                    }
                    Slt { .. } | Sltu { .. } => {
                        let cc = if matches!(ins, Slt { .. }) {
                            IntCC::SignedLessThan
                        } else {
                            IntCC::UnsignedLessThan
                        };
                        let flag = self.b.ins().icmp(cc, a, b);
                        self.b.ins().uextend(I32, flag)
                    }
                    Sllv { .. } => self.b.ins().ishl(b, a),
                    Srlv { .. } => self.b.ins().ushr(b, a),
                    Srav { .. } => self.b.ins().sshr(b, a),
                    _ => unreachable!(),
                };
                Some((rd, result))
            }
            Sll { rt, rd, shamt } | Srl { rt, rd, shamt } | Sra { rt, rd, shamt } => {
                let v = self.read(rt);
                let bits = i64::from(shamt);
                let result = match ins {
                    Sll { .. } => self.b.ins().ishl_imm_u(v, bits),
                    Srl { .. } => self.b.ins().ushr_imm_u(v, bits),
                    Sra { .. } => self.b.ins().sshr_imm_u(v, bits),
                    _ => unreachable!(),
                };
                Some((rd, result))
            }
            Addiu { rs, rt, imm_sext } => {
                let a = self.read(rs);
                Some((rt, self.b.ins().iadd_imm_s(a, i64::from(imm_sext))))
            }
            Slti { rs, rt, imm_sext } | Sltiu { rs, rt, imm_sext } => {
                let a = self.read(rs);
                let cc = if matches!(ins, Slti { .. }) {
                    IntCC::SignedLessThan
                } else {
                    IntCC::UnsignedLessThan
                };
                let flag = self.b.ins().icmp_imm_s(cc, a, i64::from(imm_sext));
                Some((rt, self.b.ins().uextend(I32, flag)))
            }
            Andi { rs, rt, imm } | Ori { rs, rt, imm } | Xori { rs, rt, imm } => {
                let a = self.read(rs);
                let imm = i64::from(imm);
                let val = match ins {
                    Andi { .. } => self.b.ins().band_imm_u(a, imm),
                    Ori { .. } => self.b.ins().bor_imm_u(a, imm),
                    Xori { .. } => self.b.ins().bxor_imm_u(a, imm),
                    _ => unreachable!(),
                };
                Some((rt, val))
            }
            Lui { rt, imm } => Some((rt, self.b.ins().iconst(I32, i64::from(imm) << 16))),
            Mfhi { rd } | Mflo { rd } => {
                let field = if matches!(ins, Mfhi { .. }) { HI } else { LO };
                Some((rd, self.b.ins().load(I32, TRUSTED, self.cpu, field)))
            }
            Mthi { rs } | Mtlo { rs } => {
                let field = if matches!(ins, Mthi { .. }) { HI } else { LO };
                let v = self.read(rs);
                self.b.ins().store(TRUSTED, v, self.cpu, field);
                None
            }
            Mult { rs, rt } | Multu { rs, rt } => {
                let a = self.read(rs);
                let b = self.read(rt);
                let hi = if matches!(ins, Mult { .. }) {
                    self.b.ins().smulhi(a, b)
                } else {
                    self.b.ins().umulhi(a, b)
                };
                let lo = self.b.ins().imul(a, b);
                self.b.ins().store(TRUSTED, hi, self.cpu, HI);
                self.b.ins().store(TRUSTED, lo, self.cpu, LO);
                self.cycles += 10;
                None
            }
            Lw { rs, rt, imm_sext }
            | Lh { rs, rt, imm_sext }
            | Lhu { rs, rt, imm_sext }
            | Lb { rs, rt, imm_sext }
            | Lbu { rs, rt, imm_sext }
            | Sw { rs, rt, imm_sext }
            | Sh { rs, rt, imm_sext }
            | Sb { rs, rt, imm_sext } => {
                // A fault in a delay slot needs the complete pending branch state.
                if self.target.is_some() {
                    return None;
                }
                let access: memory::Access = match ins {
                    Lw { .. } => memory::load::<4, false>,
                    Lh { .. } => memory::load::<2, true>,
                    Lhu { .. } => memory::load::<2, false>,
                    Lb { .. } => memory::load::<1, true>,
                    Lbu { .. } => memory::load::<1, false>,
                    Sw { .. } => memory::store::<4>,
                    Sh { .. } => memory::store::<2>,
                    Sb { .. } => memory::store::<1>,
                    _ => unreachable!(),
                };
                self.memory(access, rs, rt, imm_sext, offset);
                self.loaded = (!matches!(ins, Sw { .. } | Sh { .. } | Sb { .. })).then_some(rt);
                return Some(());
            }
            _ if ins.has_branch_delay() => self.branch(ins, offset),
            _ => return None,
        };
        self.retire(write);
        Some(())
    }

    fn branch(&mut self, ins: Instruction, offset: i64) -> Option<(u8, Value)> {
        use Instruction::*;
        // Compute targets from the live virtual PC so aliases can share code.
        let base = self.b.ins().iadd_imm_s(self.start, offset + 4);
        let after = self.b.ins().iadd_imm_s(base, 4);
        self.target = Some(match ins {
            J { target } | Jal { target } => {
                let segment = self.b.ins().band_imm_u(base, 0xf000_0000);
                self.b.ins().bor_imm_u(segment, i64::from(target) << 2)
            }
            Jr { rs } | Jalr { rs, .. } => self.read(rs),
            Beq { rs, rt, imm_sext } | Bne { rs, rt, imm_sext } => {
                let a = self.read(rs);
                let b = self.read(rt);
                let cc = if matches!(ins, Beq { .. }) {
                    IntCC::Equal
                } else {
                    IntCC::NotEqual
                };
                let cond = self.b.ins().icmp(cc, a, b);
                let taken = self.b.ins().iadd_imm_s(base, i64::from(imm_sext) << 2);
                self.b.ins().select(cond, taken, after)
            }
            Bltz { rs, imm_sext }
            | Bgez { rs, imm_sext }
            | Bltzal { rs, imm_sext }
            | Bgezal { rs, imm_sext }
            | Blez { rs, imm_sext }
            | Bgtz { rs, imm_sext } => {
                let a = self.read(rs);
                let cc = match ins {
                    Bltz { .. } | Bltzal { .. } => IntCC::SignedLessThan,
                    Bgez { .. } | Bgezal { .. } => IntCC::SignedGreaterThanOrEqual,
                    Blez { .. } => IntCC::SignedLessThanOrEqual,
                    Bgtz { .. } => IntCC::SignedGreaterThan,
                    _ => unreachable!(),
                };
                let cond = self.b.ins().icmp_imm_s(cc, a, 0);
                let taken = self.b.ins().iadd_imm_s(base, i64::from(imm_sext) << 2);
                self.b.ins().select(cond, taken, after)
            }
            _ => unreachable!(),
        });
        match ins {
            Jalr { rd, .. } => Some((rd, after)),
            Jal { .. } | Bltzal { .. } | Bgezal { .. } => Some((Cpu::DEFAULT_LINK_REG, after)),
            _ => None,
        }
    }

    fn memory(&mut self, access: memory::Access, rs: u8, rt: u8, imm: i16, offset: i64) {
        let base = self.read(rs);
        let b = &mut self.b;
        let pc = b.ins().iadd_imm_s(self.start, offset);
        b.ins().store(TRUSTED, pc, self.cpu, PC);
        let addr = b.ins().iadd_imm_s(base, i64::from(imm));
        let rt = b.ins().iconst(I32, i64::from(rt));
        let ptr = b.func.signature.params[0].value_type;
        let mut sig = Signature::new(self.host);
        sig.params.extend([AbiParam::new(ptr); 3]);
        sig.params.extend([AbiParam::new(I32); 2]);
        sig.returns.push(AbiParam::new(I32));
        let sig = b.import_signature(sig);
        let func = b.ins().iconst(ptr, access as usize as i64);
        let call = b
            .ins()
            .call_indirect(sig, func, &[self.cpu, self.bus, self.runtime, addr, rt]);
        let stop = b.inst_results(call)[0];
        let exit = b.create_block();
        let resume = b.create_block();
        b.ins().brif(stop, exit, &[], resume, &[]);
        b.switch_to_block(exit);
        self.charge_cycles();
        self.b.ins().return_(&[]);
        self.b.switch_to_block(resume);
    }
}
