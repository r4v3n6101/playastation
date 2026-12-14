use alloc::{boxed::Box, rc::Rc, vec::Vec};

use smallvec::SmallVec;

use crate::machine::{
    cpu::{Cpu, TranslationResult},
    interconnect::{RAM, RAM_SIZE},
};

use super::{PAGE_SIZE, RAM_PAGES, index::BlockIndex};

pub trait CacheEntry {
    fn num_of_ops(&self) -> usize;
}

pub struct PagedCache<T> {
    /// `phys_pc` -> [`Cached`]
    by_pc: BlockIndex<Rc<Cached<T>>>,
    /// Page -> array of [`Cached`]
    pages: Box<[Vec<u32>; RAM_PAGES]>,
}

pub struct Cached<T> {
    pub entry: T,
    pages: SmallVec<[usize; 2]>,
}

impl<T> Default for PagedCache<T> {
    fn default() -> Self {
        Self {
            by_pc: BlockIndex::default(),
            pages: Box::new([const { Vec::new() }; _]),
        }
    }
}

impl<T> PagedCache<T> {
    pub fn invalidate_all(&mut self) {
        self.pages.iter_mut().for_each(Vec::clear);
        self.by_pc.clear();
    }

    /// Returns `true` if entry is invalidated
    pub fn invalidate(&mut self, paddr: u32, cached: Option<&Cached<T>>) -> bool {
        if RAM.contains(&paddr) {
            let page = ram_offset(paddr) / PAGE_SIZE;
            while let Some(phys_pc) = self.pages[page].pop() {
                if let Some(block) = self.by_pc.remove(phys_pc) {
                    let other_pages = block.pages.iter().copied().filter(|&p| p != page);
                    self.unlink_pages(phys_pc, other_pages);
                }
            }

            if let Some(cached) = cached
                && cached.pages.contains(&page)
            {
                return true;
            }
        }

        false
    }

    pub fn get(&self, cpu: &Cpu) -> Option<Rc<Cached<T>>> {
        let TranslationResult::PhysAddr(phys_pc) = cpu.mmu.translate_addr(cpu.pc) else {
            return None;
        };

        let phys_pc = block_key(phys_pc);
        self.by_pc.get(phys_pc).map(Rc::clone)
    }

    fn unlink_pages(&mut self, phys_pc: u32, pages: impl IntoIterator<Item = usize>) {
        for page in pages {
            let entries = &mut self.pages[page];
            if let Some(index) = entries.iter().position(|&pc| pc == phys_pc) {
                entries.swap_remove(index);
            }
        }
    }
}

impl<T> PagedCache<T>
where
    T: CacheEntry,
{
    pub fn insert(&mut self, phys_pc: u32, entry: T) -> Rc<Cached<T>> {
        let phys_pc = block_key(phys_pc);

        let pages = pages_for_block(phys_pc, entry.num_of_ops());
        let block = Rc::new(Cached { entry, pages });

        if let Some(old) = self.by_pc.insert(phys_pc, Rc::clone(&block)) {
            self.unlink_pages(phys_pc, old.pages.iter().copied());
        }

        for page in &block.pages {
            self.pages[*page].push(phys_pc);
        }

        block
    }
}

fn pages_for_block(phys_pc: u32, num_ops: usize) -> SmallVec<[usize; 2]> {
    let mut pages = SmallVec::new();

    if num_ops != 0 && RAM.contains(&phys_pc) {
        let first_page = ram_offset(phys_pc) / PAGE_SIZE;
        let byte_len = num_ops
            .saturating_mul(size_of::<u32>())
            .min((RAM.end - phys_pc) as usize);
        let page_offset = phys_pc as usize & (PAGE_SIZE - 1);
        let page_count = page_offset
            .saturating_add(byte_len)
            .div_ceil(PAGE_SIZE)
            .min(RAM_PAGES);

        for offset in 0..page_count {
            // A block can continue into the next mirror at the end of RAM.
            pages.push((first_page + offset) % RAM_PAGES);
        }
    }

    pages
}

fn ram_offset(paddr: u32) -> usize {
    paddr as usize & (RAM_SIZE - 1)
}

fn block_key(paddr: u32) -> u32 {
    // Blocks span at most PAGE_SIZE bytes. Only the last mapped page can
    // continue outside RAM instead of wrapping to the first word.
    if paddr < RAM.end - PAGE_SIZE as u32 {
        ram_offset(paddr) as u32
    } else {
        paddr
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Block(usize);

    impl CacheEntry for Block {
        fn num_of_ops(&self) -> usize {
            self.0
        }
    }

    fn cpu_at(pc: u32) -> Cpu {
        Cpu {
            pc,
            ..Cpu::default()
        }
    }

    #[test]
    fn invalidation_unlinks_a_block_from_all_its_pages() {
        let mut cache = PagedCache::default();
        let pc = PAGE_SIZE as u32 - 4;
        let block = cache.insert(pc, Block(2));
        let neighbor_pc = PAGE_SIZE as u32 + 0x100;
        let neighbor = cache.insert(neighbor_pc, Block(1));

        assert!(cache.invalidate(0, Some(&block)));
        assert!(cache.get(&cpu_at(pc)).is_none());
        assert!(cache.pages[0].is_empty());
        assert_eq!(cache.pages[1].as_slice(), &[neighbor_pc]);
        assert!(Rc::ptr_eq(
            &cache.get(&cpu_at(neighbor_pc)).unwrap(),
            &neighbor
        ));
    }

    #[test]
    fn replacing_a_block_removes_its_old_page_links() {
        let pc = PAGE_SIZE as u32 - 4;
        let mut cache = PagedCache::default();
        cache.insert(pc, Block(2));

        // The new block ends before the next page, unlike the old one.
        let replacement = cache.insert(pc, Block(1));
        assert!(!cache.invalidate(PAGE_SIZE as u32, Some(&replacement)));
        assert!(Rc::ptr_eq(&cache.get(&cpu_at(pc)).unwrap(), &replacement));
        assert_eq!(cache.pages[0].as_slice(), &[pc]);
        assert!(cache.pages[1].is_empty());
    }

    #[test]
    fn reinserting_a_block_does_not_keep_invalidated_page_links() {
        let pc = PAGE_SIZE as u32 - 4;
        let mut cache = PagedCache::default();
        cache.insert(pc, Block(2));
        cache.invalidate(0, None);

        let replacement = cache.insert(pc, Block(1));
        assert!(!cache.invalidate(PAGE_SIZE as u32, Some(&replacement)));
        assert!(Rc::ptr_eq(&cache.get(&cpu_at(pc)).unwrap(), &replacement));
        assert_eq!(cache.pages[0].as_slice(), &[pc]);
        assert!(cache.pages[1].is_empty());
    }

    #[test]
    fn writes_to_ram_mirrors_invalidate_a_wrapped_block() {
        let ram_size = RAM_SIZE as u32;
        for mirror in 0..4 {
            let mut cache = PagedCache::default();
            let pc = 2 * ram_size - 12;
            let block = cache.insert(pc, Block(6));
            assert!(Rc::ptr_eq(
                &cache.get(&cpu_at(0x8000_0000 | (ram_size - 12))).unwrap(),
                &block
            ));
            assert_eq!(block.pages.as_slice(), &[RAM_PAGES - 1, 0]);

            assert!(cache.invalidate(mirror * ram_size, Some(&block)));
            assert!(cache.get(&cpu_at(0x8000_0000 | pc)).is_none());
            assert!(cache.pages[RAM_PAGES - 1].is_empty());
            assert!(cache.pages[0].is_empty());
        }
    }

    #[test]
    fn last_mirror_has_no_wrap_after_the_end_of_mapped_ram() {
        let mut cache = PagedCache::default();
        let first = RAM_SIZE as u32 - 12;
        let last = 4 * RAM_SIZE as u32 - 12;
        let wrapped = cache.insert(first, Block(6));
        assert!(cache.get(&cpu_at(last)).is_none());
        let tail = cache.insert(last, Block(6));

        assert_eq!(wrapped.pages.as_slice(), &[RAM_PAGES - 1, 0]);
        assert_eq!(tail.pages.as_slice(), &[RAM_PAGES - 1]);
        assert!(!cache.invalidate(0, Some(&tail)));
        assert!(cache.get(&cpu_at(first)).is_none());
        assert!(Rc::ptr_eq(&cache.get(&cpu_at(last)).unwrap(), &tail));
        assert!(cache.invalidate(first, Some(&tail)));
        assert!(cache.get(&cpu_at(last)).is_none());
    }

    #[test]
    fn a_block_ending_at_a_page_boundary_does_not_occupy_the_next_page() {
        let pc = PAGE_SIZE as u32 - 8;
        let mut cache = PagedCache::default();
        let block = cache.insert(pc, Block(2));

        assert!(!cache.invalidate(PAGE_SIZE as u32, Some(&block)));
        assert!(Rc::ptr_eq(&cache.get(&cpu_at(pc)).unwrap(), &block));
    }

    #[test]
    fn a_block_ending_at_ram_boundary_does_not_occupy_the_mirror_page() {
        let pc = RAM_SIZE as u32 - 8;
        let mut cache = PagedCache::default();
        let block = cache.insert(pc, Block(2));

        assert!(!cache.invalidate(RAM_SIZE as u32, Some(&block)));
        assert!(Rc::ptr_eq(&cache.get(&cpu_at(pc)).unwrap(), &block));
    }
}
