use alloc::{rc::Rc, vec::Vec};
use core::{cell::Cell, ops::Deref};

use crate::machine::{
    cpu::{Cpu, Exception, Instruction, TranslationResult},
    interconnect::{RAM_SIZE, Region, region_of},
};

mod block;
mod index;

// Split the aligned word index into 10 page bits and 10 slot bits.
// The root only needs the pages occupied by RAM and BIOS.
const SLOTS: usize = 1 << 10;
const PAGE_SIZE: usize = SLOTS * size_of::<u32>();
const RAM_PAGES: usize = RAM_SIZE / PAGE_SIZE;
pub(super) const MAX_BLOCK_LEN: usize = SLOTS;

// Only RAM has write tracking. Scratchpad and MMIO must be fetched live.
pub(super) fn cacheable_pc(cpu: &Cpu) -> Option<u32> {
    let TranslationResult::PhysAddr(pc) = cpu.mmu.translate_addr(cpu.pc) else {
        return None;
    };
    (pc.is_multiple_of(4) && matches!(region_of(pc), Region::Ram | Region::Bios)).then_some(pc)
}

#[derive(Default)]
pub struct CodeCache {
    blocks: block::PagedCache<CodeBlock>,
}

pub struct CodeBlock {
    pub ops: Vec<Result<Instruction, Exception>>,
    hits: Cell<u64>,
    #[cfg(feature = "jit")]
    pub native: super::jit::NativeCode,
}

impl CodeBlock {
    pub fn new(ops: Vec<Result<Instruction, Exception>>) -> Self {
        Self {
            ops,
            hits: Cell::new(0),
            #[cfg(feature = "jit")]
            native: Default::default(),
        }
    }

    pub fn hits(&self) -> u64 {
        self.hits.get()
    }

    pub fn record_hit(&self) {
        self.hits.update(|hits| hits.saturating_add(1));
    }
}

pub struct CodeBlockHandle {
    inner: Rc<block::Cached<CodeBlock>>,
}

/// Links never keep a destination alive. Only the cache and the single
/// currently executing block hold strong references during execution.
#[cfg(feature = "jit")]
pub(super) struct BlockLink {
    pc: u32,
    target: alloc::rc::Weak<block::Cached<CodeBlock>>,
}

#[cfg(feature = "jit")]
impl BlockLink {
    pub fn new(pc: u32, target: &CodeBlockHandle) -> Self {
        Self {
            pc,
            target: Rc::downgrade(&target.inner),
        }
    }

    pub fn resolve(&self, pc: u32) -> Option<CodeBlockHandle> {
        if self.pc != pc {
            return None;
        }
        self.target.upgrade().map(|inner| CodeBlockHandle { inner })
    }
}

impl block::CacheEntry for CodeBlock {
    fn num_of_ops(&self) -> usize {
        self.ops.len()
    }
}

impl Deref for CodeBlockHandle {
    type Target = CodeBlock;

    fn deref(&self) -> &Self::Target {
        &self.inner.entry
    }
}

impl CodeCache {
    pub fn invalidate_all(&mut self) {
        self.blocks.invalidate_all();
    }

    pub fn invalidate_addr(&mut self, paddr: u32) {
        self.blocks.invalidate(paddr, None);
    }

    pub fn invalidate_block(&mut self, paddr: u32, handle: &CodeBlockHandle) -> bool {
        self.blocks.invalidate(paddr, Some(&*handle.inner))
    }

    pub fn insert(&mut self, paddr: u32, block: CodeBlock) -> CodeBlockHandle {
        CodeBlockHandle {
            inner: self.blocks.insert(paddr, block),
        }
    }

    pub fn get(&self, cpu: &Cpu) -> Option<CodeBlockHandle> {
        self.blocks.get(cpu).map(|inner| CodeBlockHandle { inner })
    }
}
