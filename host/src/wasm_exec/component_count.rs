//! The compiled-unit count and the flattened-instance cap (ADR-0082, ADR-0164), shared by restactd and the
//! trusted wasm runner so both refuse the same uploads. It uses only `std` and `wasmparser`: other crates
//! include this file by `#[path]`, so it can name nothing from `crate::`.

/// Boot default for `RESTACT_MAX_COMPONENT_FUNCTIONS` (ADR-0082).
pub(crate) const DEFAULT_MAX_COMPONENT_FUNCTIONS: usize = 50_000;

/// The most component instances one upload may flatten to, the root counting one. Wasmtime inlines the
/// component graph, so nested instantiation multiplies compile work (roughly with the square of the
/// instance count) in a way no per-definition count sees. Real components instantiate a handful of
/// nested components once each (ADR-0082).
pub(crate) const MAX_COMPONENT_INSTANCES: u64 = 2048;

/// What an upload will cost to compile, as `count_compiled_units` measures it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CompileUnits {
    /// Units against `RESTACT_MAX_COMPONENT_FUNCTIONS`.
    pub(crate) units: u64,
    /// Component instances after flattening, the root counting one.
    pub(crate) instances: u64,
}

/// Most type cost one signature is charged, so one huge type cannot make the walk itself costly.
const MAX_SIGNATURE_COST: u32 = 1 << 20;
/// Most graph steps all signature costings of one upload may take; past it every further signature is
/// charged `MAX_SIGNATURE_COST`.
const SIGNATURE_STEP_BUDGET: u64 = 20_000_000;

/// The weight of one canonical lift or lower: its two functions plus an eighth of the signature's cost,
/// which tracks the fused adapter's measured compile time (ADR-0082). Small signatures weigh 2.
fn entry_weight(signature_cost: u32) -> u64 {
    2 + u64::from(signature_cost) / 8
}

struct TypeNode {
    own: u32,
    edges: Box<[u32]>,
    /// No opaque type (`TypeGraph::leaf`) is reachable from this node.
    solid: bool,
    /// Summed `own` over this node and every distinct node reachable from it, capped.
    reach: u32,
}

/// Component-level types, costed once when declared (a type only refers to earlier ones).
struct TypeGraph {
    nodes: Vec<TypeNode>,
    seen: Vec<u32>,
    stamp: u32,
    steps: u64,
    /// The dearest function type declared so far, the cost of a function reached through an instance
    /// export, and the dearest self-contained type, the cost of an opaque one.
    max_func: u32,
    max_solid: u32,
}

impl TypeGraph {
    fn new() -> Self {
        TypeGraph { nodes: Vec::new(), seen: Vec::new(), stamp: 0, steps: 0, max_func: 0, max_solid: 0 }
    }

    fn add(&mut self, own: u32, edges: Vec<u32>, func: bool) -> u32 {
        let id = self.nodes.len() as u32;
        self.stamp = self.stamp.wrapping_add(1);
        self.seen.push(0);
        let mut total = u64::from(own);
        let mut stack: Vec<u32> = edges.clone();
        // Pushing an edge costs a step whether or not its target was seen, so duplicate edges cannot
        // make one walk cost more CPU than the budget allows.
        self.steps += edges.len() as u64;
        while let Some(n) = stack.pop() {
            let s = &mut self.seen[n as usize];
            if *s == self.stamp {
                continue;
            }
            *s = self.stamp;
            self.steps += 1;
            total += u64::from(self.nodes[n as usize].own);
            if total >= u64::from(MAX_SIGNATURE_COST) || self.steps > SIGNATURE_STEP_BUDGET {
                total = u64::from(MAX_SIGNATURE_COST);
                break;
            }
            self.steps += self.nodes[n as usize].edges.len() as u64;
            if self.steps > SIGNATURE_STEP_BUDGET {
                total = u64::from(MAX_SIGNATURE_COST);
                break;
            }
            stack.extend(self.nodes[n as usize].edges.iter().copied());
        }
        let reach = total.min(u64::from(MAX_SIGNATURE_COST)) as u32;
        let solid = edges.iter().all(|&e| self.nodes[e as usize].solid);
        if func {
            self.max_func = self.max_func.max(reach);
        }
        if solid {
            self.max_solid = self.max_solid.max(reach);
        }
        self.nodes.push(TypeNode { own, edges: edges.into_boxed_slice(), solid, reach });
        id
    }

    /// A type the walk cannot see into (an alias or an abstract import) is as dear as the dearest
    /// self-contained type so far.
    fn leaf(&mut self) -> u32 {
        let own = 1 + self.max_solid;
        let id = self.nodes.len() as u32;
        self.seen.push(0);
        self.nodes.push(TypeNode { own, edges: Box::new([]), solid: false, reach: own.min(MAX_SIGNATURE_COST) });
        id
    }

    fn cost(&self, id: Option<u32>, unresolved: u32) -> u32 {
        id.and_then(|i| self.nodes.get(i as usize)).map_or(unresolved, |n| n.reach)
    }
}

/// A component index-space entry for what a frame instantiates: the id of a nested definition.
type CompSlot = usize;

/// One component being parsed: the units of its own canonical entries and the weighted cost of
/// everything it instantiates, plus its component, type and function index spaces.
struct CompFrame {
    units: u64,
    instances: u64,
    comps: Vec<CompSlot>,
    types: Vec<u32>,
    funcs: Vec<Option<u32>>,
}

fn count_core_funcs(g: &wasmparser::RecGroup) -> u64 {
    g.types().filter(|t| matches!(t.composite_type.inner, wasmparser::CompositeInnerType::Func(_))).count() as u64
}

fn count_core_type(t: &wasmparser::CoreType<'_>, fixed: &mut u64) {
    use wasmparser::{CoreType, ModuleTypeDeclaration};
    match t {
        CoreType::Rec(g) => *fixed = fixed.saturating_add(count_core_funcs(g)),
        CoreType::Module(decls) => {
            for d in decls.iter() {
                if let ModuleTypeDeclaration::Type(g) = d {
                    *fixed = fixed.saturating_add(count_core_funcs(g));
                }
            }
        }
    }
}

fn val_edge(v: &wasmparser::ComponentValType, ids: &[u32], edges: &mut Vec<u32>) {
    if let wasmparser::ComponentValType::Type(i) = v {
        if let Some(&n) = ids.get(*i as usize) {
            edges.push(n);
        }
    }
}

/// Add one component type to `g` and return its node. An instance or component type is a node of its
/// declaration count; its own declarations are walked for their core function types and function types.
fn add_component_type(g: &mut TypeGraph, ids: &[u32], ct: &wasmparser::ComponentType<'_>, fixed: &mut u64) -> u32 {
    use wasmparser::{
        ComponentDefinedType as D, ComponentType as T, ComponentTypeDeclaration as C, InstanceTypeDeclaration as I,
    };
    let mut edges = Vec::new();
    match ct {
        T::Defined(d) => {
            let own = match d {
                D::Primitive(_) => 1,
                D::Record(fs) => {
                    fs.iter().for_each(|(_, v)| val_edge(v, ids, &mut edges));
                    1 + fs.len()
                }
                D::Variant(cs) => {
                    cs.iter().filter_map(|c| c.ty.as_ref()).for_each(|v| val_edge(v, ids, &mut edges));
                    1 + cs.len()
                }
                D::List(v) | D::Option(v) | D::FixedLengthList(v, _) => {
                    val_edge(v, ids, &mut edges);
                    2
                }
                D::Map(k, v) => {
                    val_edge(k, ids, &mut edges);
                    val_edge(v, ids, &mut edges);
                    3
                }
                D::Tuple(ts) => {
                    ts.iter().for_each(|v| val_edge(v, ids, &mut edges));
                    1 + ts.len()
                }
                D::Flags(ns) | D::Enum(ns) => 1 + ns.len(),
                D::Result { ok, err } => {
                    ok.iter().chain(err.iter()).for_each(|v| val_edge(v, ids, &mut edges));
                    3
                }
                D::Own(i) | D::Borrow(i) => {
                    edges.extend(ids.get(*i as usize).copied());
                    2
                }
                D::Future(v) | D::Stream(v) => {
                    v.iter().for_each(|v| val_edge(v, ids, &mut edges));
                    2
                }
            };
            g.add(own.min(u32::MAX as usize) as u32, edges, false)
        }
        T::Func(f) => {
            f.params.iter().for_each(|(_, v)| val_edge(v, ids, &mut edges));
            f.result.iter().for_each(|v| val_edge(v, ids, &mut edges));
            let own = 1 + f.params.len() + usize::from(f.result.is_some());
            g.add(own as u32, edges, true)
        }
        T::Resource { .. } => g.add(1, edges, false),
        T::Component(decls) => {
            let mut local: Vec<u32> = Vec::new();
            for d in decls.iter() {
                match d {
                    C::CoreType(t) => count_core_type(t, fixed),
                    C::Type(t) => {
                        let n = add_component_type(g, &local, t, fixed);
                        local.push(n);
                    }
                    C::Alias(a) => decl_alias(g, &mut local, a),
                    C::Export { ty, .. } => decl_type_ref(g, &mut local, ty),
                    C::Import(i) => decl_type_ref(g, &mut local, &i.ty),
                }
            }
            g.add(1 + decls.len() as u32, edges, false)
        }
        T::Instance(decls) => {
            let mut local: Vec<u32> = Vec::new();
            for d in decls.iter() {
                match d {
                    I::CoreType(t) => count_core_type(t, fixed),
                    I::Type(t) => {
                        let n = add_component_type(g, &local, t, fixed);
                        local.push(n);
                    }
                    I::Alias(a) => decl_alias(g, &mut local, a),
                    I::Export { ty, .. } => decl_type_ref(g, &mut local, ty),
                }
            }
            g.add(1 + decls.len() as u32, edges, false)
        }
    }
}

/// An alias inside a type declaration adds a type only when it aliases one.
fn decl_alias(g: &mut TypeGraph, local: &mut Vec<u32>, a: &wasmparser::ComponentAlias<'_>) {
    use wasmparser::{ComponentAlias, ComponentExternalKind, ComponentOuterAliasKind};
    if matches!(
        a,
        ComponentAlias::InstanceExport { kind: ComponentExternalKind::Type, .. }
            | ComponentAlias::Outer { kind: ComponentOuterAliasKind::Type, .. }
    ) {
        let n = g.leaf();
        local.push(n);
    }
}

/// An import or export inside a type declaration adds a type only when it is a type.
fn decl_type_ref(g: &mut TypeGraph, local: &mut Vec<u32>, ty: &wasmparser::ComponentTypeRef) {
    if let wasmparser::ComponentTypeRef::Type(b) = ty {
        let n = match b {
            wasmparser::TypeBounds::Eq(i) => local.get(*i as usize).copied(),
            _ => None,
        };
        let n = n.unwrap_or_else(|| g.leaf());
        local.push(n);
    }
}

/// Count what compiling `bytes` makes Cranelift build, or name the construct the host refuses to cost.
/// Core modules compile once however often they are instantiated, so each module's defined functions and
/// function types (a trampoline each, used or not; a rec group counts every member) and every core type
/// in a component, including those inside component type declarations, count once. Component-level work
/// counts once per flattened instantiation of the component holding it: a component's cost is its own
/// canonical entries plus the cost of each component it instantiates. Each lift and lower weighs
/// `entry_weight` of its function type. A component that is never instantiated still counts once. A
/// component-typed import or an instance-export alias of a component is refused, because the cost of what
/// it names cannot be known before compiling. Bytes that do not parse stop the count and are left for the
/// compile to refuse.
pub(crate) fn count_compiled_units(bytes: &[u8]) -> std::result::Result<CompileUnits, String> {
    use wasmparser::{
        CanonicalFunction, ComponentAlias, ComponentExternalKind, ComponentInstance, ComponentOuterAliasKind,
        ComponentTypeRef, Encoding, Parser, Payload,
    };
    let mut fixed = 0u64;
    let mut g = TypeGraph::new();
    // Per finished component definition: (units, instances, instantiated anywhere).
    let mut defs: Vec<(u64, u64, bool)> = Vec::new();
    // The open modules (`None`) and components (`Some`), innermost last.
    let mut stack: Vec<Option<CompFrame>> = Vec::new();
    let mut root = (0u64, 1u64);
    // `parse_all` descends into nested modules and components itself.
    for payload in Parser::new(0).parse_all(bytes) {
        let Ok(payload) = payload else { break };
        match payload {
            Payload::Version { encoding, .. } => stack.push(match encoding {
                Encoding::Component => {
                    Some(CompFrame { units: 0, instances: 1, comps: Vec::new(), types: Vec::new(), funcs: Vec::new() })
                }
                Encoding::Module => None,
            }),
            Payload::End(_) => {
                let Some(top) = stack.pop() else { break };
                if let Some(f) = top {
                    match stack.last_mut() {
                        Some(Some(parent)) => {
                            defs.push((f.units, f.instances, false));
                            parent.comps.push(defs.len() - 1);
                        }
                        _ => root = (f.units, f.instances),
                    }
                }
            }
            Payload::FunctionSection(r) => fixed = fixed.saturating_add(r.count() as u64),
            Payload::TypeSection(r) => {
                for t in r {
                    let Ok(t) = t else { break };
                    fixed = fixed.saturating_add(count_core_funcs(&t));
                }
            }
            Payload::CoreTypeSection(r) => {
                for t in r {
                    let Ok(t) = t else { break };
                    count_core_type(&t, &mut fixed);
                }
            }
            Payload::ComponentTypeSection(r) => {
                for t in r {
                    let Ok(t) = t else { break };
                    let Some(Some(f)) = stack.last_mut() else { continue };
                    let n = add_component_type(&mut g, &f.types, &t, &mut fixed);
                    f.types.push(n);
                }
            }
            Payload::ComponentCanonicalSection(r) => {
                let Some(Some(f)) = stack.last_mut() else { continue };
                for c in r {
                    let Ok(c) = c else { break };
                    let w = match c {
                        CanonicalFunction::Lift { type_index, .. } => {
                            let ty = f.types.get(type_index as usize).copied();
                            f.funcs.push(ty);
                            entry_weight(g.cost(ty, g.max_func))
                        }
                        CanonicalFunction::Lower { func_index, .. } => {
                            let ty = f.funcs.get(func_index as usize).copied().flatten();
                            entry_weight(g.cost(ty, g.max_func))
                        }
                        _ => 2,
                    };
                    f.units = f.units.saturating_add(w);
                }
            }
            Payload::ComponentImportSection(r) => {
                let Some(Some(f)) = stack.last_mut() else { continue };
                for i in r {
                    let Ok(i) = i else { break };
                    match i.ty {
                        ComponentTypeRef::Component(_) => {
                            return Err("component declares a component-typed import; define nested components inside the component".to_string())
                        }
                        ComponentTypeRef::Type(b) => {
                            let n = match b {
                                wasmparser::TypeBounds::Eq(t) => f.types.get(t as usize).copied(),
                                _ => None,
                            };
                            f.types.push(n.unwrap_or_else(|| g.leaf()));
                        }
                        ComponentTypeRef::Func(t) => f.funcs.push(f.types.get(t as usize).copied()),
                        _ => {}
                    }
                }
            }
            Payload::ComponentExportSection(r) => {
                let Some(Some(f)) = stack.last_mut() else { continue };
                for e in r {
                    let Ok(e) = e else { break };
                    match e.kind {
                        ComponentExternalKind::Component => {
                            if let Some(&c) = f.comps.get(e.index as usize) {
                                f.comps.push(c);
                            }
                        }
                        ComponentExternalKind::Type => {
                            let n = f.types.get(e.index as usize).copied().unwrap_or_else(|| g.leaf());
                            f.types.push(n);
                        }
                        ComponentExternalKind::Func => {
                            let t = f.funcs.get(e.index as usize).copied().flatten();
                            f.funcs.push(t);
                        }
                        _ => {}
                    }
                }
            }
            Payload::ComponentAliasSection(r) => {
                for al in r {
                    let Ok(al) = al else { break };
                    match al {
                        ComponentAlias::InstanceExport { kind: ComponentExternalKind::Component, .. } => {
                            return Err("component aliases a component out of an instance; define nested components inside the component".to_string())
                        }
                        ComponentAlias::InstanceExport { kind: ComponentExternalKind::Type, .. } => {
                            let n = g.leaf();
                            if let Some(Some(f)) = stack.last_mut() {
                                f.types.push(n);
                            }
                        }
                        ComponentAlias::InstanceExport { kind: ComponentExternalKind::Func, .. } => {
                            if let Some(Some(f)) = stack.last_mut() {
                                f.funcs.push(None);
                            }
                        }
                        ComponentAlias::Outer { kind: ComponentOuterAliasKind::Component, count, index } => {
                            let found = stack
                                .len()
                                .checked_sub(count as usize)
                                .and_then(|d| d.checked_sub(1))
                                .and_then(|d| stack.get(d))
                                .and_then(|f| f.as_ref())
                                .and_then(|f| f.comps.get(index as usize).copied());
                            if let (Some(c), Some(Some(f))) = (found, stack.last_mut()) {
                                f.comps.push(c);
                            }
                        }
                        ComponentAlias::Outer { kind: ComponentOuterAliasKind::Type, count, index } => {
                            let found = stack
                                .len()
                                .checked_sub(count as usize)
                                .and_then(|d| d.checked_sub(1))
                                .and_then(|d| stack.get(d))
                                .and_then(|f| f.as_ref())
                                .and_then(|f| f.types.get(index as usize).copied());
                            let n = found.unwrap_or_else(|| g.leaf());
                            if let Some(Some(f)) = stack.last_mut() {
                                f.types.push(n);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Payload::ComponentInstanceSection(r) => {
                for i in r {
                    let Ok(i) = i else { break };
                    let ComponentInstance::Instantiate { component_index, .. } = i else { continue };
                    let Some(Some(f)) = stack.last_mut() else { continue };
                    let Some(&id) = f.comps.get(component_index as usize) else { continue };
                    defs[id].2 = true;
                    f.units = f.units.saturating_add(defs[id].0);
                    f.instances = f.instances.saturating_add(defs[id].1);
                }
            }
            _ => {}
        }
    }
    // A definition nothing instantiates still counts once.
    let orphans = defs.iter().filter(|d| !d.2).fold(0u64, |a, d| a.saturating_add(d.0));
    Ok(CompileUnits { units: fixed.saturating_add(root.0).saturating_add(orphans), instances: root.1 })
}

/// Refuse a component whose flattened instance count passes `MAX_COMPONENT_INSTANCES` or whose
/// compiled-unit count passes `limit`, naming the whole total. The error says which kind of refusal it is:
/// `true` for a refused construct, `false` for a count over a limit. The compile child runs it so the
/// parent never parses upload bytes.
pub(crate) fn check_component_count(bytes: &[u8], limit: usize) -> std::result::Result<(), (bool, String)> {
    let c = count_compiled_units(bytes).map_err(|e| (true, e))?;
    if c.instances > MAX_COMPONENT_INSTANCES {
        return Err((
            false,
            format!(
                "component instantiates {} nested component instances; the limit is {MAX_COMPONENT_INSTANCES}",
                c.instances
            ),
        ));
    }
    if c.units > limit as u64 {
        return Err((false, format!("component compiles {} functions, types and trampolines; the limit is {limit} (RESTACT_MAX_COMPONENT_FUNCTIONS)", c.units)));
    }
    Ok(())
}
