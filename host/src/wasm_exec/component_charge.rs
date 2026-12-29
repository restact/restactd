//! What one loaded component is charged against `RESTACT_LOADED_COMPONENTS_MAX_BYTES` (ADR-0168).
use std::ops::Range;
use wasmtime::component::Component;
use wasmtime_environ::collections::{TryIndexMap, TryPrimaryMap, TryString, TryVec};
use wasmtime_environ::component::{
    CanonicalOptions, CanonicalOptionsDataModel, CompiledComponentInfo, Component as ComponentInfo, ComponentArtifacts,
    ComponentExtern, ComponentExternData, ComponentTypes, CoreDef, CoreExport, DefinedResourceIndex, Export,
    ExportIndex, ExportItem, ExtractCallback, ExtractMemory, ExtractPostReturn, ExtractRealloc, ExtractTable,
    GlobalInitializer, ImportIndex, InstantiateModule, LinearMemoryOptions, NameMap, OptionsIndex, Resource,
    ResourceIndex, RuntimeComponentInstanceIndex, RuntimeImportIndex, StringEncoding, TrampolineIndex, TypeDef,
    UnsafeIntrinsic,
};
use wasmtime_environ::object::elf::FileHeader64;
use wasmtime_environ::object::read::elf::{FileHeader, SectionHeader};
use wasmtime_environ::object::Endianness;
use wasmtime_environ::{
    Atom, CompiledFunctionsTable, CompiledModuleInfo, DefinedGlobalIndex, DefinedTableIndex, EngineOrModuleTypeIndex,
    FuncIndex, FunctionName, FunctionType, Global, GlobalConstValue, GlobalIndex, Initializer, Memory, MemoryIndex,
    MemoryInitialization, Metadata, Module, ModuleExports, ModuleInternedTypeIndex, ModuleStartup, ModuleTypes,
    PassiveElemIndex, RuntimeDataIndex, StaticModuleIndex, StringPool, Table, TableIndex, Tag, TagIndex, TypeIndex,
    WasmChecksum, WasmCompositeInnerType, WasmCompositeType, WasmFieldType, WasmRefType, WasmSubType, WasmValType,
};

/// The charge is a multiple of this, and every charge includes one.
pub(crate) const CHARGE_GRANULE: u64 = 64 * 1024;
/// The largest compiled artifact the host accepts.
pub(crate) const MAX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;
/// No entry is charged more than this: twice the artifact cap.
pub(crate) const CEILING: u64 = 2 * MAX_ARTIFACT_BYTES;
/// The operator's variable.
pub(crate) const VARIABLE: &str = "RESTACT_LOADED_COMPONENTS_MAX_BYTES";

/// The version byte of the census encoding; bumped when the encoding or any coefficient changes.
pub(crate) const CENSUS_VERSION: u8 = 1;

/// Bytes charged per counted item, in field order (see [`Census`]): twice the heap one item took, rounded up to 16 B;
/// a pooled field (5, 6, 16, 17) takes the largest over its kinds.
pub(crate) const C_FUNCTION: u64 = 80;
pub(crate) const C_CORE_EXPORT: u64 = 320;
pub(crate) const C_CORE_IMPORT: u64 = 320;
pub(crate) const C_GLOBAL: u64 = 144;
pub(crate) const C_MEMORY_TABLE_TAG: u64 = 320;
pub(crate) const C_SEGMENT: u64 = 64;
pub(crate) const C_TABLE_SLOT: u64 = 8;
pub(crate) const C_TYPE_ENTRY: u64 = 32;
pub(crate) const C_MODULE: u64 = 16_384;
pub(crate) const C_TYPE: u64 = 1_120;
pub(crate) const C_VALTYPE: u64 = 112;
pub(crate) const C_TYPE_BYTE: u64 = 80;
pub(crate) const C_EXPORT_ITEM: u64 = 288;
pub(crate) const C_EXPORT_NAME: u64 = 512;
pub(crate) const C_INITIALIZER: u64 = 256;
pub(crate) const C_COMPONENT_IMPORT: u64 = 256;
pub(crate) const C_CANONICAL: u64 = 256;
pub(crate) const C_ARGUMENT: u64 = 160;
/// Field 19: never below 176 B.
pub(crate) const C_INTERNED_STRING: u64 = 224;

/// The counted items of a component, read from the compiled form Wasmtime decodes at every load, in field
/// order 1 to 19. The encoding is a version byte then each field as a little-endian `u64`: 153 bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Census {
    /// 1. Functions of every core module, defined and imported.
    pub functions: u64,
    /// 2. Core exports.
    pub core_exports: u64,
    /// 3. Core imports (module initializers).
    pub core_imports: u64,
    /// 4. Globals, defined and imported.
    pub globals: u64,
    /// 5. Memories, tables and tags.
    pub memories_tables_tags: u64,
    /// 6. Data segments and passive element segments.
    pub segments: u64,
    /// 7. Precomputed table slots, gaps included.
    pub table_slots: u64,
    /// 8. Module type entries (declared types, before interning).
    pub type_entries: u64,
    /// 9. Static modules, adapters included.
    pub modules: u64,
    /// 10. Interned core types.
    pub core_types: u64,
    /// 11. Valtypes of function types' parameters and results, struct fields, an array's element.
    pub core_valtypes: u64,
    /// 12. Component type bytes, less the core types' share.
    pub component_type_bytes: u64,
    /// 13. Component export items.
    pub export_items: u64,
    /// 14. Component export names, in every exported instance's map.
    pub export_names: u64,
    /// 15. Component initializers.
    pub initializers: u64,
    /// 16. Component imports, their runtime imports and path segments.
    pub component_imports: u64,
    /// 17. Canonical entries: trampolines, options, imported and defined resources.
    pub canonical_entries: u64,
    /// 18. Arguments of the module instantiations.
    pub instantiation_args: u64,
    /// 19. Distinct strings in the modules' string pools (names of exports, imports and modules).
    pub interned_strings: u64,
}

impl Census {
    fn fields(&self) -> [u64; FIELDS] {
        let Census {
            functions,
            core_exports,
            core_imports,
            globals,
            memories_tables_tags,
            segments,
            table_slots,
            type_entries,
            modules,
            core_types,
            core_valtypes,
            component_type_bytes,
            export_items,
            export_names,
            initializers,
            component_imports,
            canonical_entries,
            instantiation_args,
            interned_strings,
        } = self;
        [
            *functions,
            *core_exports,
            *core_imports,
            *globals,
            *memories_tables_tags,
            *segments,
            *table_slots,
            *type_entries,
            *modules,
            *core_types,
            *core_valtypes,
            *component_type_bytes,
            *export_items,
            *export_names,
            *initializers,
            *component_imports,
            *canonical_entries,
            *instantiation_args,
            *interned_strings,
        ]
    }

    /// The bytes sealed beside the artifact: a version byte first, then 19 little-endian `u64`s.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(ENCODED_LEN);
        out.push(CENSUS_VERSION);
        for f in self.fields() {
            out.extend_from_slice(&f.to_le_bytes());
        }
        out
    }

    /// The inverse of [`encode`](Self::encode); an unknown version, a length other than 153, a trailing byte or a
    /// buffer over 1 KiB is an error.
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_ENCODED_LEN {
            return Err(format!("census of {} bytes is over {MAX_ENCODED_LEN}", bytes.len()));
        }
        let (version, rest) = bytes.split_first().ok_or("census is empty")?;
        if *version != CENSUS_VERSION {
            return Err(format!("census version {version}, expected {CENSUS_VERSION}"));
        }
        if rest.len() != ENCODED_LEN - 1 {
            return Err(format!("census of {} bytes, expected {ENCODED_LEN}", bytes.len()));
        }
        let mut f = [0u64; FIELDS];
        let (chunks, _) = rest.as_chunks::<8>();
        for (slot, chunk) in f.iter_mut().zip(chunks) {
            *slot = u64::from_le_bytes(*chunk);
        }
        let [functions, core_exports, core_imports, globals, memories_tables_tags, segments, table_slots, type_entries, modules, core_types, core_valtypes, component_type_bytes, export_items, export_names, initializers, component_imports, canonical_entries, instantiation_args, interned_strings] =
            f;
        Ok(Census {
            functions,
            core_exports,
            core_imports,
            globals,
            memories_tables_tags,
            segments,
            table_slots,
            type_entries,
            modules,
            core_types,
            core_valtypes,
            component_type_bytes,
            export_items,
            export_names,
            initializers,
            component_imports,
            canonical_entries,
            instantiation_args,
            interned_strings,
        })
    }
}

const FIELDS: usize = 19;
const ENCODED_LEN: usize = 1 + 8 * FIELDS;
/// The census field of a sealed entry is never longer than this.
const MAX_ENCODED_LEN: usize = 1024;

/// The coefficients in field order.
const COEFFICIENTS: [u64; FIELDS] = [
    C_FUNCTION,
    C_CORE_EXPORT,
    C_CORE_IMPORT,
    C_GLOBAL,
    C_MEMORY_TABLE_TAG,
    C_SEGMENT,
    C_TABLE_SLOT,
    C_TYPE_ENTRY,
    C_MODULE,
    C_TYPE,
    C_VALTYPE,
    C_TYPE_BYTE,
    C_EXPORT_ITEM,
    C_EXPORT_NAME,
    C_INITIALIZER,
    C_COMPONENT_IMPORT,
    C_CANONICAL,
    C_ARGUMENT,
    C_INTERNED_STRING,
];

fn n(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

fn add(slot: &mut u64, by: u64) -> Result<(), String> {
    *slot = slot.checked_add(by).ok_or("census count overflows")?;
    Ok(())
}

/// Holds a value the census reaches but does not count to `Copy`: a type that is `Copy` owns no heap, so a
/// Wasmtime upgrade that gives one a collection fails the build here (ADR-0168 D1).
fn leaf<T: Copy>(_: &T) {}

/// The same for a type reached only through a collection the census counts by length.
fn leaf_type<T: Copy>() {}

/// Call only on an artifact this process's Wasmtime has just serialized: the walk trusts its own decode.
///
/// The census of a serialized artifact: its `.wasmtime.info` section decoded as Wasmtime decodes it at load. A
/// non-ELF artifact, a missing section, a decode failure or a remainder after the decode is an error.
pub(crate) fn census_of(artifact: &[u8]) -> Result<Census, String> {
    let info = info_section(artifact)?;
    census_of_info(info)
}

/// The `.wasmtime.info` section's bytes, found the way Wasmtime's `CodeMemory::new` finds them.
fn info_section(elf: &[u8]) -> Result<&[u8], String> {
    let header = FileHeader64::<Endianness>::parse(elf).map_err(|e| format!("artifact is not an ELF: {e}"))?;
    let endian = header.endian().map_err(|e| format!("artifact header: {e}"))?;
    let section_headers = header.section_headers(endian, elf).map_err(|e| format!("artifact sections: {e}"))?;
    let strings = header.section_strings(endian, elf, section_headers).map_err(|e| format!("artifact strings: {e}"))?;
    let sections = header.sections(endian, elf).map_err(|e| format!("artifact sections: {e}"))?;
    for section in sections.iter() {
        let name = section.name(endian, strings).map_err(|e| format!("artifact section name: {e}"))?;
        if name == wasmtime_environ::obj::ELF_WASMTIME_INFO.as_bytes() {
            return section.data(endian, elf).map_err(|e| format!("artifact info section: {e}"));
        }
    }
    Err("artifact has no .wasmtime.info section".to_string())
}

/// The decode and count of the info section's own bytes, with `postcard::take_from_bytes` and an empty remainder.
pub(crate) fn census_of_info(info: &[u8]) -> Result<Census, String> {
    let (artifacts, rest): (ComponentArtifacts, &[u8]) =
        postcard::take_from_bytes(info).map_err(|e| format!("artifact metadata does not decode: {e}"))?;
    if !rest.is_empty() {
        return Err(format!("artifact metadata has {} trailing bytes", rest.len()));
    }
    count(&artifacts)
}

/// The structures Wasmtime decodes at load that this census walks (`ComponentArtifacts`, `CompiledComponentInfo`,
/// `Component`, `CompiledModuleInfo`, `Metadata`, `Module`, `FunctionType`, `FunctionName`) are destructured with no
/// `..`. `ComponentTypes`, `ModuleTypes`, `CompiledFunctionsTable`, `ModuleExports`, `StringPool` and
/// `WasmFuncType` keep private fields the build cannot see into, so a collection an upgrade adds inside one of
/// them is caught by the measured-heap test, not the build. `ComponentTypes` is counted whole by encoded size; the
/// others are counted through public lengths or bounded by D1's table. Each counted collection carries its type,
/// the enums that hold or select a collection are matched with no `_` arm, and every other value reached is held to
/// `Copy` by [`leaf`] (ADR-0168 D1).
fn count(artifacts: &ComponentArtifacts) -> Result<Census, String> {
    let ComponentArtifacts { ty, info, table, types, static_modules, checksum } = artifacts;
    // Fixed per component: the base pays for them.
    leaf(ty);
    leaf::<WasmChecksum>(checksum);
    // The compiled-functions table's rows belong to functions, trampolines and types, counted below.
    let _table: &CompiledFunctionsTable = table;
    let CompiledComponentInfo { component } = info;
    let mut c = Census::default();

    // Field 12: the component type tables, whose fields are private, by encoded size less the core types' share.
    let all = postcard::experimental::serialized_size(types).map_err(|e| format!("component types: {e}"))?;
    let types: &ComponentTypes = types;
    let module_types: &ModuleTypes = types.module_types();
    let core = postcard::experimental::serialized_size(module_types).map_err(|e| format!("core types: {e}"))?;
    add(&mut c.component_type_bytes, n(all.saturating_sub(core)))?;
    // Fields 10 and 11.
    add(&mut c.core_types, n(module_types.len_types()))?;
    for (_, sub) in module_types.wasm_types() {
        add(&mut c.core_valtypes, valtypes(sub))?;
    }

    // Field 9 and everything inside each module.
    let static_modules: &TryPrimaryMap<StaticModuleIndex, CompiledModuleInfo> = static_modules;
    add(&mut c.modules, n(static_modules.len()))?;
    for (_, m) in static_modules.iter() {
        count_module(&mut c, m)?;
    }
    count_component(&mut c, component)?;
    Ok(c)
}

// The exact container type is the point of the bindings: a changed one must fail the build.
#[allow(clippy::borrowed_box)]
fn valtypes(sub: &WasmSubType) -> u64 {
    let WasmSubType { is_final, supertype, composite_type } = sub;
    leaf(is_final);
    leaf(supertype);
    let WasmCompositeType { inner, shared } = composite_type;
    leaf(shared);
    match inner {
        WasmCompositeInnerType::Func(f) => n(f.params().len()) + n(f.results().len()),
        WasmCompositeInnerType::Struct(s) => {
            let fields: &Box<[WasmFieldType]> = &s.fields;
            n(fields.len())
        }
        WasmCompositeInnerType::Array(a) => {
            leaf(a);
            1
        }
        WasmCompositeInnerType::Cont(k) => {
            leaf(k);
            0
        }
        WasmCompositeInnerType::Exn(e) => {
            leaf(&e.func_ty);
            let fields: &Box<[WasmFieldType]> = &e.fields;
            n(fields.len())
        }
    }
}

fn count_module(c: &mut Census, m: &CompiledModuleInfo) -> Result<(), String> {
    let CompiledModuleInfo { module, meta, func_names, checksum } = m;
    let Metadata { has_unparsed_debuginfo, code_section_offset, has_wasm_debuginfo, dwarf } = meta;
    // Fixed per module, so field 9 pays for them; the DWARF list has one slot per section kind.
    leaf(has_unparsed_debuginfo);
    leaf(code_section_offset);
    leaf(has_wasm_debuginfo);
    leaf(checksum);
    let dwarf: &TryVec<(u8, Range<u64>)> = dwarf;
    for (kind, Range { start, end }) in dwarf {
        leaf(kind);
        leaf(start);
        leaf(end);
    }
    // At most one name per function, paid by field 1.
    let func_names: &TryVec<FunctionName> = func_names;
    for FunctionName { idx, offset, len } in func_names {
        leaf(idx);
        leaf(offset);
        leaf(len);
    }
    let Module {
        module_index,
        strings,
        name,
        initializers,
        exports,
        startup,
        table_initialization,
        memory_initialization,
        passive_elements,
        runtime_data,
        types,
        num_imported_funcs,
        num_imported_tables,
        num_imported_memories,
        num_imported_globals,
        num_imported_tags,
        needs_gc_heap,
        has_shadow_memories,
        component_internal,
        num_escaped_funcs,
        functions,
        tables,
        memories,
        globals,
        global_initializers,
        tags,
    } = module;
    // Fixed per module, or restating a length counted below.
    leaf(module_index);
    leaf::<Option<Atom>>(name);
    leaf(num_imported_funcs);
    leaf(num_imported_tables);
    leaf(num_imported_memories);
    leaf(num_imported_globals);
    leaf(num_imported_tags);
    leaf(needs_gc_heap);
    leaf(has_shadow_memories);
    leaf(component_internal);
    leaf(num_escaped_funcs);
    // One per defined global, paid by field 4.
    let _: &TryVec<(DefinedGlobalIndex, GlobalConstValue)> = global_initializers;
    leaf_type::<(DefinedGlobalIndex, GlobalConstValue)>();
    match startup {
        ModuleStartup::None => {}
        ModuleStartup::Always(ty) | ModuleStartup::IfMemoriesNeedInit(ty) => leaf::<EngineOrModuleTypeIndex>(ty),
    }
    match memory_initialization {
        MemoryInitialization::Segmented => {}
        // One entry per memory, paid by field 5.
        MemoryInitialization::Static { map } => {
            let _: &TryPrimaryMap<MemoryIndex, Option<(u64, RuntimeDataIndex)>> = map;
            leaf_type::<Option<(u64, RuntimeDataIndex)>>();
        }
    }

    // Field 19: the pool's own copy of every distinct string.
    let strings: &StringPool = strings;
    add(&mut c.interned_strings, n(strings.len()))?;
    let functions: &TryPrimaryMap<FuncIndex, FunctionType> = functions;
    add(&mut c.functions, n(functions.len()))?;
    for FunctionType { signature, func_ref } in functions.values() {
        leaf(signature);
        leaf(func_ref);
    }
    // One map entry per export, paid by field 2. The sets of exported global, memory and table indices that each
    // decode rebuilds take at most two bits an index and 32 B each, within fields 4, 5 and 9.
    let exports: &ModuleExports = exports;
    add(&mut c.core_exports, n(exports.iter().len()))?;
    for (atom, entity) in exports.iter() {
        leaf(atom);
        leaf(entity);
    }
    let initializers: &TryVec<Initializer> = initializers;
    for init in initializers.iter() {
        match init {
            Initializer::Import { name, field, index } => {
                leaf(name);
                leaf(field);
                leaf(index);
                add(&mut c.core_imports, 1)?;
            }
        }
    }
    let globals: &TryPrimaryMap<GlobalIndex, Global> = globals;
    let memories: &TryPrimaryMap<MemoryIndex, Memory> = memories;
    let tables: &TryPrimaryMap<TableIndex, Table> = tables;
    let tags: &TryPrimaryMap<TagIndex, Tag> = tags;
    leaf_type::<(Global, Memory, Table, Tag)>();
    add(&mut c.globals, n(globals.len()))?;
    add(&mut c.memories_tables_tags, n(memories.len()))?;
    add(&mut c.memories_tables_tags, n(tables.len()))?;
    add(&mut c.memories_tables_tags, n(tags.len()))?;
    let runtime_data: &TryPrimaryMap<RuntimeDataIndex, Range<u32>> = runtime_data;
    let passive_elements: &TryPrimaryMap<PassiveElemIndex, (WasmRefType, u64)> = passive_elements;
    leaf_type::<WasmRefType>();
    for Range { start, end } in runtime_data.values() {
        leaf(start);
        leaf(end);
    }
    add(&mut c.segments, n(runtime_data.len()))?;
    add(&mut c.segments, n(passive_elements.len()))?;
    let table_initialization: &TryPrimaryMap<DefinedTableIndex, TryVec<FuncIndex>> = table_initialization;
    for (_, slots) in table_initialization.iter() {
        add(&mut c.table_slots, n(slots.len()))?;
    }
    let types: &TryPrimaryMap<TypeIndex, EngineOrModuleTypeIndex> = types;
    add(&mut c.type_entries, n(types.len()))?;
    Ok(())
}

fn count_component(c: &mut Census, component: &ComponentInfo) -> Result<(), String> {
    let ComponentInfo {
        import_types,
        imports,
        exports,
        export_items,
        initializers,
        num_runtime_instances,
        num_runtime_component_instances,
        num_runtime_memories,
        num_runtime_tables,
        num_runtime_reallocs,
        num_runtime_callbacks,
        num_runtime_post_returns,
        trampolines,
        unsafe_intrinsics,
        num_lowerings,
        num_resources,
        num_future_tables,
        num_stream_tables,
        num_error_context_tables,
        imported_resources,
        defined_resource_instances,
        options,
    } = component;
    // Fixed-size counters and arrays, paid by the base.
    leaf(num_runtime_instances);
    leaf(num_runtime_component_instances);
    leaf(num_runtime_memories);
    leaf(num_runtime_tables);
    leaf(num_runtime_reallocs);
    leaf(num_runtime_callbacks);
    leaf(num_runtime_post_returns);
    leaf(unsafe_intrinsics);
    leaf(num_lowerings);
    leaf(num_resources);
    leaf(num_future_tables);
    leaf(num_stream_tables);
    leaf(num_error_context_tables);

    // Field 16.
    let import_types: &TryPrimaryMap<ImportIndex, (TryString, ComponentExtern)> = import_types;
    add(&mut c.component_imports, n(import_types.len()))?;
    for (_, (name, ext)) in import_types.iter() {
        let _: &TryString = name;
        let ComponentExtern { data, ty } = ext;
        classify_extern_data(data);
        classify_type_def(ty);
    }
    let imports: &TryPrimaryMap<RuntimeImportIndex, (ImportIndex, TryVec<TryString>)> = imports;
    add(&mut c.component_imports, n(imports.len()))?;
    for (_, (import, path)) in imports.iter() {
        leaf(import);
        let path: &TryVec<TryString> = path;
        add(&mut c.component_imports, n(path.len()))?;
    }

    // Fields 13 and 14.
    let export_items: &TryPrimaryMap<ExportIndex, Export> = export_items;
    add(&mut c.export_items, n(export_items.len()))?;
    let exports: &NameMap<TryString, (ExportIndex, ComponentExternData)> = exports;
    add(&mut c.export_names, n(exports.raw_iter().count()))?;
    for (_, item) in export_items.iter() {
        match item {
            Export::LiftedFunction { ty, func, options } => {
                leaf(ty);
                leaf(options);
                classify_core_def(func);
            }
            Export::ModuleStatic { ty, index } => {
                leaf(ty);
                leaf(index);
            }
            Export::ModuleImport { ty, import } => {
                leaf(ty);
                leaf(import);
            }
            Export::Instance { ty, exports } => {
                leaf(ty);
                let exports: &NameMap<TryString, (ExportIndex, ComponentExternData)> = exports;
                add(&mut c.export_names, n(exports.raw_iter().count()))?;
                for (_, (idx, data)) in exports.raw_iter() {
                    leaf(idx);
                    classify_extern_data(data);
                }
            }
            Export::Type(def) => classify_type_def(def),
        }
    }
    for (_, (idx, data)) in exports.raw_iter() {
        leaf(idx);
        classify_extern_data(data);
    }

    // Fields 15 and 18.
    let initializers: &TryVec<GlobalInitializer> = initializers;
    add(&mut c.initializers, n(initializers.len()))?;
    for init in initializers {
        match init {
            GlobalInitializer::InstantiateModule(inst, instance) => {
                leaf(instance);
                match inst {
                    InstantiateModule::Static(idx, args) => {
                        leaf(idx);
                        let args: &TryVec<CoreDef> = args;
                        add(&mut c.instantiation_args, n(args.len()))?;
                        args.iter().for_each(classify_core_def);
                    }
                    InstantiateModule::Import(idx, map) => {
                        leaf(idx);
                        let map: &TryIndexMap<TryString, TryIndexMap<TryString, CoreDef>> = map;
                        for inner in map.values() {
                            add(&mut c.instantiation_args, n(inner.len()))?;
                            inner.values().for_each(classify_core_def);
                        }
                    }
                }
            }
            GlobalInitializer::LowerImport { index, import } => {
                leaf(index);
                leaf(import);
            }
            GlobalInitializer::ExtractMemory(ExtractMemory { index, export }) => {
                leaf(index);
                classify_core_export(export);
            }
            GlobalInitializer::ExtractRealloc(ExtractRealloc { index, def }) => {
                leaf(index);
                classify_core_def(def);
            }
            GlobalInitializer::ExtractCallback(ExtractCallback { index, def }) => {
                leaf(index);
                classify_core_def(def);
            }
            GlobalInitializer::ExtractPostReturn(ExtractPostReturn { index, def }) => {
                leaf(index);
                classify_core_def(def);
            }
            GlobalInitializer::ExtractTable(ExtractTable { index, export }) => {
                leaf(index);
                classify_core_export(export);
            }
            GlobalInitializer::Resource(Resource { index, rep, dtor, instance }) => {
                leaf(index);
                leaf::<WasmValType>(rep);
                leaf(instance);
                if let Some(def) = dtor {
                    classify_core_def(def);
                }
            }
        }
    }

    // Field 17.
    let trampolines: &TryPrimaryMap<TrampolineIndex, ModuleInternedTypeIndex> = trampolines;
    let options: &TryPrimaryMap<OptionsIndex, CanonicalOptions> = options;
    let imported_resources: &TryPrimaryMap<ResourceIndex, RuntimeImportIndex> = imported_resources;
    let defined_resource_instances: &TryPrimaryMap<DefinedResourceIndex, RuntimeComponentInstanceIndex> =
        defined_resource_instances;
    leaf_type::<(ModuleInternedTypeIndex, RuntimeImportIndex, RuntimeComponentInstanceIndex)>();
    add(&mut c.canonical_entries, n(trampolines.len()))?;
    add(&mut c.canonical_entries, n(options.len()))?;
    add(&mut c.canonical_entries, n(imported_resources.len()))?;
    add(&mut c.canonical_entries, n(defined_resource_instances.len()))?;
    for (_, o) in options.iter() {
        let CanonicalOptions { instance, string_encoding, callback, post_return, async_, core_type, data_model } = o;
        leaf(instance);
        leaf(callback);
        leaf(post_return);
        leaf(async_);
        leaf(core_type);
        match string_encoding {
            StringEncoding::Utf8 | StringEncoding::Utf16 | StringEncoding::CompactUtf16 => {}
        }
        match data_model {
            CanonicalOptionsDataModel::Gc {} => {}
            CanonicalOptionsDataModel::LinearMemory(LinearMemoryOptions { memory, realloc }) => {
                leaf(memory);
                leaf(realloc);
            }
        }
    }
    Ok(())
}

/// A core definition names an instance's export or a trampoline; a name's bytes are in the image and its entry
/// is the instantiation argument or initializer that holds it, so nothing is added here.
fn classify_core_def(def: &CoreDef) {
    match def {
        CoreDef::Export(e) => classify_core_export(e),
        CoreDef::InstanceFlags(i) => leaf(i),
        CoreDef::Trampoline(t) => leaf(t),
        CoreDef::UnsafeIntrinsic(u) => leaf::<UnsafeIntrinsic>(u),
    }
}

fn classify_core_export<T: Copy>(e: &CoreExport<T>) {
    let CoreExport { instance, item } = e;
    leaf(instance);
    match item {
        ExportItem::Index(i) => leaf(i),
        ExportItem::Name(s) => {
            let _: &TryString = s;
        }
    }
}

fn classify_extern_data(d: &ComponentExternData) {
    let ComponentExternData { implements, external_id } = d;
    let _: (&Option<TryString>, &Option<TryString>) = (implements, external_id);
}

fn classify_type_def(t: &TypeDef) {
    match t {
        TypeDef::Component(i) => leaf(i),
        TypeDef::ComponentInstance(i) => leaf(i),
        TypeDef::ComponentFunc(i) => leaf(i),
        TypeDef::Interface(i) => leaf(i),
        TypeDef::Module(i) => leaf(i),
        TypeDef::CoreFunc(i) => leaf(i),
        TypeDef::Resource(i) => leaf(i),
    }
}

/// `round_up(64 KiB + 2 * image_len + the census terms, 64 KiB)`, saturating at `u64::MAX` (over the ceiling).
pub(crate) fn charge(image_len: u64, census: &Census) -> u64 {
    let sum = || -> Option<u64> {
        let mut total = CHARGE_GRANULE.checked_add(image_len.checked_mul(2)?)?;
        for (n, c) in census.fields().into_iter().zip(COEFFICIENTS) {
            total = total.checked_add(n.checked_mul(c)?)?;
        }
        total.checked_add(CHARGE_GRANULE - 1).map(|t| t / CHARGE_GRANULE * CHARGE_GRANULE)
    };
    sum().unwrap_or(u64::MAX)
}

/// The charge of a loaded component, from its compiled image and its census.
pub(crate) fn component_charge(component: &Component, census: &Census) -> u64 {
    let range = component.image_range();
    let len = (range.end as usize).saturating_sub(range.start as usize);
    charge(n(len), census)
}

/// True when the charge is above [`CEILING`]; such a compile is refused.
#[cfg(test)]
pub(crate) fn exceeds_ceiling(image_len: u64, census: &Census) -> bool {
    exceeds(CEILING, image_len, census)
}

fn exceeds(ceiling: u64, image_len: u64, census: &Census) -> bool {
    charge(image_len, census) > ceiling
}

/// The fixed `invalid-component` detail for a component charged above `ceiling`; the parent writes it from its own
/// ceiling, whatever a compile child said (ADR-0168 D8).
pub(crate) fn ceiling_detail(ceiling: u64) -> String {
    format!("the compiled component needs more memory to keep loaded than this host allows ({ceiling} bytes)")
}

/// True for [`ceiling_detail`]'s sentence at any ceiling.
pub(crate) fn is_ceiling_detail(text: &str) -> bool {
    let ceiling = text.rsplit_once('(').and_then(|(_, rest)| rest.strip_suffix(" bytes)")?.parse().ok());
    ceiling.is_some_and(|n| ceiling_detail(n) == text)
}

/// The refusal text for a charge over the ceiling; [`charged_bytes`] reads the number back.
fn over_ceiling(charged: u64, ceiling: u64) -> String {
    format!("charged {charged} bytes, over the ceiling of {ceiling}")
}

/// The charge a refusal text from [`over_ceiling`] reports, or none for any other text.
pub(crate) fn charged_bytes(why: &str) -> Option<u64> {
    why.strip_prefix("charged ")?.split_once(' ')?.0.parse().ok()
}

/// What a compile or an open of a cached entry holds a component to. One policy serves the in-process compile, the
/// compile child and the cache open, so a census is decoded and charged by the same two functions everywhere.
#[derive(Clone)]
pub(crate) struct CensusPolicy {
    pub ceiling: u64,
    /// Test hook, in-process compiles only: the census decode fails.
    #[cfg(test)]
    pub decode_fault: bool,
    /// Test counter: loads that began a compile, in this process or a child.
    #[cfg(test)]
    pub compiles: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Default for CensusPolicy {
    fn default() -> Self {
        CensusPolicy {
            ceiling: CEILING,
            #[cfg(test)]
            decode_fault: false,
            #[cfg(test)]
            compiles: Default::default(),
        }
    }
}

impl CensusPolicy {
    /// The census of a freshly serialized `artifact`, refused when it cannot be read or when its charge, with the
    /// artifact's length as the image, is over the ceiling. The compile's side of [`Self::admit`].
    pub(crate) fn check_artifact(&self, artifact: &[u8]) -> Result<Census, String> {
        #[cfg(test)]
        if self.decode_fault {
            return Err("census decode fault injected".to_string());
        }
        let census = census_of(artifact)?;
        self.within(artifact.len() as u64, census)
    }

    /// The census sealed beside an artifact of `artifact_len` bytes, decoded strictly and charged as
    /// [`Self::check_artifact`] does. The open's side: only the sealed census is read, never the artifact's metadata.
    pub(crate) fn admit(&self, sealed: &[u8], artifact_len: usize) -> Result<Census, String> {
        let census = Census::decode(sealed)?;
        self.within(artifact_len as u64, census)
    }

    fn within(&self, image_len: u64, census: Census) -> Result<Census, String> {
        if exceeds(self.ceiling, image_len, &census) {
            return Err(over_ceiling(charge(image_len, &census), self.ceiling));
        }
        Ok(census)
    }

    /// Count a compile that is about to begin.
    pub(crate) fn note_compile(&self) {
        #[cfg(test)]
        self.compiles.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The smallest accepted bound: the ceiling.
pub(crate) fn floor() -> u64 {
    CEILING
}

/// The bound when the variable is unset: four times [`floor`].
pub(crate) fn default_bound() -> u64 {
    4 * floor()
}

/// The bound from the environment; `Err` names [`VARIABLE`] and is a boot refusal.
pub(crate) fn resolve(lookup: impl Fn(&str) -> Option<String>) -> Result<u64, String> {
    let floor = floor();
    let bound = crate::boot::parse_u64_strict(VARIABLE, lookup(VARIABLE).as_deref(), default_bound())?;
    if bound < floor {
        return Err(format!("{VARIABLE}={bound} is below the floor of {floor} bytes ({} MiB)", floor >> 20));
    }
    Ok(bound)
}
