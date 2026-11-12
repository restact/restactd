//! What one loaded component is charged against `RESTACT_LOADED_COMPONENTS_MAX_BYTES` (ADR-0168).
use wasmtime::component::Component;
use wasmtime_environ::component::{
    CanonicalOptions, CanonicalOptionsDataModel, CompiledComponentInfo, Component as ComponentInfo, ComponentArtifacts,
    ComponentExtern, ComponentExternData, CoreDef, CoreExport, Export, ExportItem, ExtractCallback, ExtractMemory,
    ExtractPostReturn, ExtractRealloc, ExtractTable, GlobalInitializer, InstantiateModule, LinearMemoryOptions,
    Resource, StringEncoding, TypeDef,
};
use wasmtime_environ::object::elf::FileHeader64;
use wasmtime_environ::object::read::elf::{FileHeader, SectionHeader};
use wasmtime_environ::object::Endianness;
use wasmtime_environ::{
    CompiledModuleInfo, FunctionName, Initializer, MemoryInitialization, Metadata, Module, ModuleStartup, WasmCompositeInnerType,
    WasmCompositeType, WasmSubType,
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
/// Field 19, a placeholder until fitted; never below 176 B.
pub(crate) const C_INTERNED_STRING: u64 = 224;

/// The counted items of a component, read from the compiled form Wasmtime decodes at every load, in field
/// order 1 to 18. The encoding is a version byte then each field as a little-endian `u64`: 145 bytes.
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
        // Not yet counted or encoded.
        let _ = interned_strings;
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
        ]
    }

    /// The bytes sealed beside the artifact: a version byte first, then 18 little-endian `u64`s.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(ENCODED_LEN);
        out.push(CENSUS_VERSION);
        for f in self.fields() {
            out.extend_from_slice(&f.to_le_bytes());
        }
        out
    }

    /// The inverse of [`encode`](Self::encode); an unknown version, a length other than 145, a trailing byte or a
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
        let [functions, core_exports, core_imports, globals, memories_tables_tags, segments, table_slots, type_entries, modules, core_types, core_valtypes, component_type_bytes, export_items, export_names, initializers, component_imports, canonical_entries, instantiation_args] =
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
            interned_strings: 0,
        })
    }
}

const FIELDS: usize = 18;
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
];

fn n(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

/// Running sums for the census; every addition is checked and an overflow is an error.
#[derive(Default)]
struct Tally(Census);

fn add(slot: &mut u64, by: u64) -> Result<(), String> {
    *slot = slot.checked_add(by).ok_or("census count overflows")?;
    Ok(())
}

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

/// Every field of every structure the load decodes is bound here by name, so a field Wasmtime adds fails the build
/// until it is classified (ADR-0168 D1).
fn count(artifacts: &ComponentArtifacts) -> Result<Census, String> {
    let ComponentArtifacts { ty, info, table, types, static_modules, checksum } = artifacts;
    // Fixed per component: the base pays for them.
    let _ = (ty, checksum);
    // The compiled-functions table's rows belong to functions, trampolines and types, which are counted below.
    let _ = table;
    let CompiledComponentInfo { component } = info;
    let mut t = Tally::default();

    // Field 12: the component type tables, whose fields are private, by encoded size less the core types' share.
    let all = postcard::experimental::serialized_size(types).map_err(|e| format!("component types: {e}"))?;
    let module_types = types.module_types();
    let core = postcard::experimental::serialized_size(module_types).map_err(|e| format!("core types: {e}"))?;
    add(&mut t.0.component_type_bytes, n(all.saturating_sub(core)))?;
    // Fields 10 and 11.
    add(&mut t.0.core_types, n(module_types.len_types()))?;
    for (_, sub) in module_types.wasm_types() {
        add(&mut t.0.core_valtypes, valtypes(sub))?;
    }

    // Field 9 and everything inside each module.
    let static_modules: &wasmtime_environ::PrimaryMap<wasmtime_environ::StaticModuleIndex, CompiledModuleInfo> =
        static_modules;
    add(&mut t.0.modules, n(static_modules.len()))?;
    for (_, m) in static_modules.iter() {
        count_module(&mut t.0, m)?;
    }
    count_component(&mut t.0, component)?;
    Ok(t.0)
}

fn valtypes(sub: &WasmSubType) -> u64 {
    let WasmSubType { is_final, supertype, composite_type } = sub;
    let _ = (is_final, supertype);
    let WasmCompositeType { inner, shared } = composite_type;
    let _ = shared;
    match inner {
        WasmCompositeInnerType::Func(f) => n(f.params().len()) + n(f.results().len()),
        WasmCompositeInnerType::Struct(s) => n(s.fields.len()),
        WasmCompositeInnerType::Array(_) => 1,
        WasmCompositeInnerType::Cont(_) => 0,
        WasmCompositeInnerType::Exn(e) => n(e.fields.len()),
    }
}

fn count_module(c: &mut Census, m: &CompiledModuleInfo) -> Result<(), String> {
    let CompiledModuleInfo { module, meta, func_names, checksum } = m;
    let Metadata { has_unparsed_debuginfo, code_section_offset, has_wasm_debuginfo, dwarf } = meta;
    // Fixed per module: field 9 pays for them; the DWARF list is bounded by the section kinds.
    let _ = (has_unparsed_debuginfo, code_section_offset, has_wasm_debuginfo, dwarf, checksum);
    // A function's name belongs to the function (field 1).
    let _: &Vec<FunctionName> = func_names;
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
        num_escaped_funcs,
        functions,
        tables,
        memories,
        globals,
        global_initializers,
        tags,
    } = module;
    // Fixed per module, or owned by a counted item: a string's bytes are in the image and its allocation is in its
    // owner's coefficient; the counters restate lengths counted below.
    let _ = (
        module_index,
        strings,
        name,
        num_imported_funcs,
        num_imported_tables,
        num_imported_memories,
        num_imported_globals,
        num_imported_tags,
        needs_gc_heap,
        num_escaped_funcs,
        global_initializers,
    );
    match startup {
        ModuleStartup::None => {}
        ModuleStartup::Always(ty) | ModuleStartup::IfMemoriesNeedInit(ty) => {
            let _ = ty;
        }
    }
    match memory_initialization {
        MemoryInitialization::Segmented => {}
        // One entry per memory, owned by it (field 5).
        MemoryInitialization::Static { map } => {
            let _ = map;
        }
    }
    add(&mut c.functions, n(functions.len()))?;
    add(&mut c.core_exports, n(exports.len()))?;
    for init in initializers.iter() {
        match init {
            Initializer::Import { name, field, index } => {
                let _ = (name, field, index);
                add(&mut c.core_imports, 1)?;
            }
        }
    }
    add(&mut c.globals, n(globals.len()))?;
    add(&mut c.memories_tables_tags, n(memories.len()))?;
    add(&mut c.memories_tables_tags, n(tables.len()))?;
    add(&mut c.memories_tables_tags, n(tags.len()))?;
    add(&mut c.segments, n(runtime_data.len()))?;
    add(&mut c.segments, n(passive_elements.len()))?;
    for (_, slots) in table_initialization.iter() {
        add(&mut c.table_slots, n(slots.len()))?;
    }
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
    // Fixed-size counters and arrays, paid by the base, or restating lengths counted in this function.
    let _ = (
        num_runtime_instances,
        num_runtime_component_instances,
        num_runtime_memories,
        num_runtime_tables,
        num_runtime_reallocs,
        num_runtime_callbacks,
        num_runtime_post_returns,
        unsafe_intrinsics,
        num_lowerings,
        num_resources,
        num_future_tables,
        num_stream_tables,
        num_error_context_tables,
    );

    // Field 16.
    add(&mut c.component_imports, n(import_types.len()))?;
    for (_, (name, ext)) in import_types.iter() {
        let _: &String = name;
        let ComponentExtern { data, ty } = ext;
        classify_extern_data(data);
        classify_type_def(ty);
    }
    add(&mut c.component_imports, n(imports.len()))?;
    for (_, (_, path)) in imports.iter() {
        add(&mut c.component_imports, n(path.len()))?;
    }

    // Fields 13 and 14.
    add(&mut c.export_items, n(export_items.len()))?;
    add(&mut c.export_names, n(exports.raw_iter().count()))?;
    for (_, item) in export_items.iter() {
        match item {
            Export::LiftedFunction { ty, func, options } => {
                let _ = (ty, options);
                classify_core_def(func);
            }
            Export::ModuleStatic { ty, index } => {
                let _ = (ty, index);
            }
            Export::ModuleImport { ty, import } => {
                let _ = (ty, import);
            }
            Export::Instance { ty, exports } => {
                let _ = ty;
                add(&mut c.export_names, n(exports.raw_iter().count()))?;
                for (_, (idx, data)) in exports.raw_iter() {
                    let _ = idx;
                    classify_extern_data(data);
                }
            }
            Export::Type(def) => classify_type_def(def),
        }
    }
    for (_, (idx, data)) in exports.raw_iter() {
        let _ = idx;
        classify_extern_data(data);
    }

    // Fields 15 and 18.
    let initializers: &Vec<GlobalInitializer> = initializers;
    add(&mut c.initializers, n(initializers.len()))?;
    for init in initializers {
        match init {
            GlobalInitializer::InstantiateModule(inst, instance) => {
                let _ = instance;
                match inst {
                    InstantiateModule::Static(idx, args) => {
                        let _ = idx;
                        add(&mut c.instantiation_args, n(args.len()))?;
                        args.iter().for_each(classify_core_def);
                    }
                    InstantiateModule::Import(idx, map) => {
                        let _ = idx;
                        for inner in map.values() {
                            add(&mut c.instantiation_args, n(inner.len()))?;
                            inner.values().for_each(classify_core_def);
                        }
                    }
                }
            }
            GlobalInitializer::LowerImport { index, import } => {
                let _ = (index, import);
            }
            GlobalInitializer::ExtractMemory(ExtractMemory { index, export }) => {
                let _ = index;
                classify_core_export(export);
            }
            GlobalInitializer::ExtractRealloc(ExtractRealloc { index, def }) => {
                let _ = index;
                classify_core_def(def);
            }
            GlobalInitializer::ExtractCallback(ExtractCallback { index, def }) => {
                let _ = index;
                classify_core_def(def);
            }
            GlobalInitializer::ExtractPostReturn(ExtractPostReturn { index, def }) => {
                let _ = index;
                classify_core_def(def);
            }
            GlobalInitializer::ExtractTable(ExtractTable { index, export }) => {
                let _ = index;
                classify_core_export(export);
            }
            GlobalInitializer::Resource(Resource { index, rep, dtor, instance }) => {
                let _ = (index, rep, instance);
                if let Some(def) = dtor {
                    classify_core_def(def);
                }
            }
        }
    }

    // Field 17.
    add(&mut c.canonical_entries, n(trampolines.len()))?;
    add(&mut c.canonical_entries, n(options.len()))?;
    add(&mut c.canonical_entries, n(imported_resources.len()))?;
    add(&mut c.canonical_entries, n(defined_resource_instances.len()))?;
    for (_, o) in options.iter() {
        let CanonicalOptions { instance, string_encoding, callback, post_return, async_, core_type, data_model } = o;
        let _ = (instance, callback, post_return, async_, core_type);
        match string_encoding {
            StringEncoding::Utf8 | StringEncoding::Utf16 | StringEncoding::CompactUtf16 => {}
        }
        match data_model {
            CanonicalOptionsDataModel::Gc {} => {}
            CanonicalOptionsDataModel::LinearMemory(LinearMemoryOptions { memory, realloc }) => {
                let _ = (memory, realloc);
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
        CoreDef::InstanceFlags(i) => {
            let _ = i;
        }
        CoreDef::Trampoline(t) => {
            let _ = t;
        }
        CoreDef::UnsafeIntrinsic(u) => {
            let _ = u;
        }
    }
}

fn classify_core_export<T>(e: &CoreExport<T>) {
    let CoreExport { instance, item } = e;
    let _ = instance;
    match item {
        ExportItem::Index(i) => {
            let _ = i;
        }
        ExportItem::Name(s) => {
            let _: &String = s;
        }
    }
}

fn classify_extern_data(d: &ComponentExternData) {
    let ComponentExternData { implements, external_id } = d;
    let _: (&Option<String>, &Option<String>) = (implements, external_id);
}

fn classify_type_def(t: &TypeDef) {
    match t {
        TypeDef::Component(i) => {
            let _ = i;
        }
        TypeDef::ComponentInstance(i) => {
            let _ = i;
        }
        TypeDef::ComponentFunc(i) => {
            let _ = i;
        }
        TypeDef::Interface(i) => {
            let _ = i;
        }
        TypeDef::Module(i) => {
            let _ = i;
        }
        TypeDef::CoreFunc(i) => {
            let _ = i;
        }
        TypeDef::Resource(i) => {
            let _ = i;
        }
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
pub(crate) fn exceeds_ceiling(image_len: u64, census: &Census) -> bool {
    charge(image_len, census) > CEILING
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
    let Some(v) = lookup(VARIABLE) else { return Ok(default_bound()) };
    let floor = floor();
    match v.trim().parse::<u64>() {
        Ok(bound) if bound >= floor => Ok(bound),
        Ok(_) => Err(format!("{VARIABLE}={v:?} is below the floor of {floor} bytes (128 MiB)")),
        Err(_) => Err(format!("{VARIABLE}={v:?} is not a whole number of bytes (at least {floor})")),
    }
}
