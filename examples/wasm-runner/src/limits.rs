//! The store's resource limiter, with restactd's values (`host/src/wasm_exec/lifecycle.rs` pool
//! totals, `host/src/wasi_limits.rs` table cap, `HostState`'s limiter) and the header's memory cap.
//!
//! restactd enforces its totals through the pooling allocator; this build has none, so each total is
//! a limiter method instead (Wasmtime consults it before creating an instance, memory or table):
//!
//! | restactd pool total                              | enforced by                       |
//! |--------------------------------------------------|-----------------------------------|
//! | `total_core_instances`                           | `instances()`                     |
//! | `total_component_instances`                      | none: a store holds one component |
//! | `total_memories`                                 | `memories()`                      |
//! | `total_tables`                                   | `tables()`                        |
//! | `table_elements`                                 | `table_growing` (all tables)      |
//! | the verb's memory ceiling                        | `memory_growing` (all memories)   |
//!
//! `config::tests` holds the numbers to `wasm-runner.json`, and the tests below hold each method to
//! its number.
use wasmtime::ResourceLimiter;

pub const TOTAL_COMPONENT_INSTANCES: usize = 1000;
pub const TOTAL_CORE_INSTANCES: usize = 1000;
pub const TOTAL_MEMORIES: usize = 256;
pub const TOTAL_TABLES: usize = 256;
pub const TABLE_ELEMENTS: usize = 100_000;

pub struct Limiter {
    max_memory: usize,
    memory: usize,
    table_elements: usize,
    denied: bool,
}

impl Limiter {
    pub fn new(max_memory: usize) -> Self {
        Self { max_memory, memory: 0, table_elements: 0, denied: false }
    }

    /// True once a growth was refused: a trap after that is the verb exceeding its memory.
    pub fn denied(&self) -> bool {
        self.denied
    }
}

impl ResourceLimiter for Limiter {
    fn memory_growing(&mut self, current: usize, desired: usize, _maximum: Option<usize>) -> wasmtime::Result<bool> {
        // Memories never shrink, and the first allocation arrives with `current == 0`; the sum covers
        // every memory of the store, and saturates so a hostile size cannot wrap it.
        let delta = desired.saturating_sub(current);
        if self.memory.saturating_add(delta) > self.max_memory {
            self.denied = true;
            Ok(false)
        } else {
            self.memory += delta;
            Ok(true)
        }
    }

    fn table_growing(&mut self, current: usize, desired: usize, _maximum: Option<usize>) -> wasmtime::Result<bool> {
        // A table's elements live in host memory outside the linear-memory cap, so all the store's
        // tables together are held to one element count.
        let delta = desired.saturating_sub(current);
        if self.table_elements.saturating_add(delta) > TABLE_ELEMENTS {
            self.denied = true;
            Ok(false)
        } else {
            self.table_elements += delta;
            Ok(true)
        }
    }

    fn instances(&self) -> usize {
        TOTAL_CORE_INSTANCES.min(TOTAL_COMPONENT_INSTANCES)
    }

    fn tables(&self) -> usize {
        TOTAL_TABLES
    }

    fn memories(&self) -> usize {
        TOTAL_MEMORIES
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_is_capped_across_all_memories_and_a_denial_is_remembered() {
        let mut l = Limiter::new(100);
        assert!(l.memory_growing(0, 60, None).unwrap());
        assert!(l.memory_growing(0, 40, None).unwrap());
        assert!(!l.denied());
        assert!(!l.memory_growing(60, 61, None).unwrap());
        assert!(l.denied());
    }

    #[test]
    fn a_hostile_size_does_not_wrap_the_sum() {
        let mut l = Limiter::new(100);
        assert!(l.memory_growing(0, 90, None).unwrap());
        assert!(!l.memory_growing(0, usize::MAX, None).unwrap());
    }

    #[test]
    fn table_elements_are_capped_across_all_tables() {
        let mut l = Limiter::new(1);
        assert!(l.table_growing(0, TABLE_ELEMENTS - 1, None).unwrap());
        assert!(l.table_growing(0, 1, None).unwrap());
        assert!(!l.denied());
        assert!(!l.table_growing(1, 2, None).unwrap());
        assert!(l.denied());
    }

    #[test]
    fn each_pool_total_has_its_limiter_method() {
        let l = Limiter::new(1);
        assert_eq!(l.instances(), TOTAL_COMPONENT_INSTANCES);
        assert_eq!(l.instances(), TOTAL_CORE_INSTANCES);
        assert_eq!(l.memories(), TOTAL_MEMORIES);
        assert_eq!(l.tables(), TOTAL_TABLES);
    }
}
