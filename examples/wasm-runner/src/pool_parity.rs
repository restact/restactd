//! The refusals restactd's pooling allocator makes when it compiles a component, applied here
//! because this build has no pool. Wasmtime's own translation and instance layout (`VMOffsets`) give
//! the sizes, at restactd's 64-bit pointer size, so the check cannot drift from the pool's figures.
//! The runner's tunables are used (no copy-on-write images), which can only count more runtime data
//! than restactd does, never less.
use wasmtime_environ::component::{
    ComponentTypesBuilder, GlobalInitializer, InstantiateModule, Translator, VMComponentOffsets,
};
use wasmtime_environ::wasmparser::{Validator, WasmFeatures};
use wasmtime_environ::{ScopeVec, Tunables, VMOffsets};

use crate::codes::{cut, err, Failure, INVALID_COMPONENT};
use crate::limits::TABLE_ELEMENTS;

/// Wasmtime's pool defaults, which restactd keeps.
const MAX_MEMORIES_PER_MODULE: usize = 1;
const MAX_TABLES_PER_MODULE: usize = 1;
/// restactd's default verb memory ceiling (`RESTACT_MAX_VERB_MEMORY_MB`).
const MAX_MEMORY_BYTES: u64 = 512 * 1024 * 1024;
/// The pool's `core_instance_size` and `component_instance_size`, default 1 MiB each.
const CORE_INSTANCE_BYTES: u64 = 1024 * 1024;
const COMPONENT_INSTANCE_BYTES: u64 = 1024 * 1024;
/// `size_of::<wasmtime::vm::Instance>()` on restactd's 64-bit build, Wasmtime 52.0.1 and its
/// features, as the pool reports it ("instance state management").
const INSTANCE_STATE_BYTES: u64 = 128;
/// The pointer size of restactd's host; the runtime build's own is 4, which is never larger.
const HOST_POINTER_BYTES: u8 = 8;

fn refuse(message: String) -> Failure {
    err(INVALID_COMPONENT, cut(message))
}

/// Refuse `bytes` if restactd's pool would: every core module, instantiated or not, then the sum
/// over the component's static instantiations.
pub fn check(bytes: &[u8]) -> Result<(), Failure> {
    // 32-bit Pulley defaults, with the engine's own non-COW and no-debug settings.
    let mut tunables = Tunables::default_u32();
    tunables.memory_init_cow = false;
    tunables.debug_guest = false;

    let mut validator = Validator::new_with_features(WasmFeatures::all());
    let mut types = ComponentTypesBuilder::new(&validator);
    let scope = ScopeVec::new();
    let (component, mut modules) = Translator::new(&tunables, &mut validator, &mut types, &scope)
        .translate(bytes)
        .map_err(|e| refuse(format!("not a valid component: {e}")))?;

    let mut sizes = Vec::new();
    for (_, translation) in modules.iter_mut() {
        translation.finalize_memory_init(&tunables, 65536, 16 << 20, types.module_types_builder_mut());
        translation.finalize_table_init(&tunables, types.module_types_builder_mut());
        let module = &translation.module;

        let memories = module.num_defined_memories();
        if memories > MAX_MEMORIES_PER_MODULE {
            return Err(refuse(format!(
                "a core module declares {memories} memories; at most {MAX_MEMORIES_PER_MODULE} is supported"
            )));
        }
        for m in module.memories.values().skip(module.num_imported_memories) {
            if m.shared || m.minimum_byte_size().map_or(true, |n| n > MAX_MEMORY_BYTES) {
                return Err(refuse(format!(
                    "a core module's memory minimum is over {MAX_MEMORY_BYTES} bytes or is shared"
                )));
            }
        }
        let tables = module.num_defined_tables();
        if tables > MAX_TABLES_PER_MODULE {
            return Err(refuse(format!(
                "a core module declares {tables} tables; at most {MAX_TABLES_PER_MODULE} is supported"
            )));
        }
        for t in module.tables.values().skip(module.num_imported_tables) {
            if t.limits.min > TABLE_ELEMENTS as u64 {
                return Err(refuse(format!("a core module's table minimum is over {TABLE_ELEMENTS} elements")));
            }
        }
        let size = INSTANCE_STATE_BYTES + u64::from(VMOffsets::new(HOST_POINTER_BYTES, module).size_of_vmctx());
        if size > CORE_INSTANCE_BYTES {
            return Err(refuse(format!(
                "a core module's instance state needs {size} bytes; at most {CORE_INSTANCE_BYTES} is supported"
            )));
        }
        sizes.push(size);
    }

    let mut total = 0u64;
    for init in &component.component.initializers {
        if let GlobalInitializer::InstantiateModule(instantiate, _) = init {
            match instantiate {
                InstantiateModule::Static(index, _) => {
                    let size = sizes.get(index.as_u32() as usize).copied().unwrap_or(u64::MAX);
                    total = total.saturating_add(size);
                }
                // An imported core module cannot be sized; the linker refuses it as a missing import,
                // as restactd does.
                InstantiateModule::Import(..) => {}
            }
        }
    }
    let total = total
        .saturating_add(u64::from(VMComponentOffsets::new(HOST_POINTER_BYTES, &component.component).size_of_vmctx()));
    if total > COMPONENT_INSTANCE_BYTES {
        return Err(refuse(format!("the component's core instances need {total} bytes of instance state; at most {COMPONENT_INSTANCE_BYTES} is supported")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pinned_limits_are_restactds() {
        assert_eq!((MAX_MEMORIES_PER_MODULE, MAX_TABLES_PER_MODULE), (1, 1));
        assert_eq!(MAX_MEMORY_BYTES, 512 * 1024 * 1024);
        assert_eq!((CORE_INSTANCE_BYTES, COMPONENT_INSTANCE_BYTES), (1 << 20, 1 << 20));
        assert_eq!(INSTANCE_STATE_BYTES, 128);
        assert_eq!(TABLE_ELEMENTS, 100_000);
    }

    fn component(body: &str) -> Vec<u8> {
        wat::parse_str(format!("(component {body})")).unwrap()
    }

    #[test]
    fn an_imported_memory_plus_a_defined_one_passes() {
        assert!(check(&component(r#"(core module (import "a" "m" (memory 1)) (memory 1))"#)).is_ok());
    }

    #[test]
    fn a_component_with_no_static_instances_passes() {
        assert!(check(&component("")).is_ok());
    }

    #[test]
    fn two_memories_or_two_tables_are_refused_even_when_nothing_instantiates_the_module() {
        let e = check(&component("(core module (memory 1) (memory 1))")).unwrap_err();
        assert_eq!(e.code, INVALID_COMPONENT);
        assert!(e.message.contains("2 memories"), "{}", e.message);
        let e = check(&component("(core module (table 1 funcref) (table 1 funcref))")).unwrap_err();
        assert!(e.message.contains("2 tables"), "{}", e.message);
    }
    use crate::pool_shapes as shapes;

    fn vector() -> serde_json::Value {
        serde_json::from_str(include_str!("../tests/pool-parity.json")).unwrap()
    }

    /// The vector's `limits` header is what restactd's own build is held to; these constants are the
    /// runner's copy, so the two cannot move apart without a test failing on one side.
    #[test]
    fn the_constants_equal_the_vectors_limits_header() {
        let v = vector();
        let l = &v["limits"];
        assert_eq!(l["instance_state_bytes"], INSTANCE_STATE_BYTES);
        assert_eq!(l["core_instance_bytes"], CORE_INSTANCE_BYTES);
        assert_eq!(l["component_instance_bytes"], COMPONENT_INSTANCE_BYTES);
        assert_eq!(l["max_memories_per_module"], MAX_MEMORIES_PER_MODULE);
        assert_eq!(l["max_tables_per_module"], MAX_TABLES_PER_MODULE);
        assert_eq!(l["max_memory_bytes"], MAX_MEMORY_BYTES);
        assert_eq!(l["table_elements"], TABLE_ELEMENTS);
        assert_eq!(
            HOST_POINTER_BYTES, 8,
            "restactd's host is 64-bit; a global costs 16 bytes at either size, a function reference does not"
        );
    }

    /// Every vector entry, generated here, hashes to the pinned bytes and gets the runner's verdict
    /// from `check` alone, so a constant moved by one unit turns a boundary entry red.
    #[test]
    fn check_gives_every_vector_entry_the_runners_verdict() {
        use sha2::{Digest, Sha256};
        let v = vector();
        let entries = v["entries"].as_array().unwrap();
        assert!(entries.len() >= 20, "{} entries", entries.len());
        let mut wrong = Vec::new();
        for e in entries {
            let name = e["name"].as_str().unwrap();
            let wasm = shapes::build(e);
            let sha: String = Sha256::digest(&wasm).iter().map(|b| format!("{b:02x}")).collect();
            if sha != e["sha256"].as_str().unwrap() {
                wrong.push(format!("{name}: the generated bytes are not the pinned ones ({sha})"));
                continue;
            }
            let got = match check(&wasm) {
                Ok(()) => "ok".to_string(),
                Err(f) => f.code,
            };
            if got != e["runner"].as_str().unwrap() {
                wrong.push(format!("{name}: the vector says {}, check answered {got}", e["runner"]));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}
