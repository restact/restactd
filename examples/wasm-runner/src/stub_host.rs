//! `StubHost`: the compiler build's implementation of every host interface. Nothing ever calls it;
//! it exists so the world check links the same typed definitions the runtime build does, and so an
//! additive change to `wit/` breaks this build until it is accounted for.
use wasmtime::component::Linker;

use crate::inner::rest_act::plugin::{compose, host, types};

#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub struct StubHost;

pub(crate) fn never<T>() -> wasmtime::Result<T> {
    Err(wasmtime::Error::msg("this runner does not provide that interface"))
}

/// Implements `object`, `event`, `identity` and `llm` for `$t` as traps. The runtime build uses it
/// for the interfaces it does not forward yet.
macro_rules! trap_interfaces {
    ($t:ty) => {
        const _: () = {
        use $crate::inner::rest_act::plugin::{event, identity, llm, object, types};
        impl object::Host for $t {
            fn path(&mut self) -> wasmtime::Result<Option<String>> {
                $crate::stub_host::never()
            }
            fn get(&mut self, _: String) -> wasmtime::Result<Option<object::PropertyValue>> {
                $crate::stub_host::never()
            }
            fn set(&mut self, _: String, _: object::PropertyValue) -> wasmtime::Result<Result<(), types::InvocationError>> {
                $crate::stub_host::never()
            }
            fn get_at(&mut self, _: String, _: String) -> wasmtime::Result<Option<object::PropertyValue>> {
                $crate::stub_host::never()
            }
            fn set_at(&mut self, _: String, _: String, _: object::PropertyValue) -> wasmtime::Result<Result<(), types::InvocationError>> {
                $crate::stub_host::never()
            }
            fn set_at_if(
                &mut self,
                _: String,
                _: String,
                _: object::PropertyValue,
                _: Option<object::PropertyValue>,
            ) -> wasmtime::Result<Result<(), types::InvocationError>> {
                $crate::stub_host::never()
            }
            fn remove(&mut self, _: String) -> wasmtime::Result<Result<(), types::InvocationError>> {
                $crate::stub_host::never()
            }
            fn remove_at(&mut self, _: String, _: String) -> wasmtime::Result<Result<(), types::InvocationError>> {
                $crate::stub_host::never()
            }
            fn shape(&mut self) -> wasmtime::Result<object::ObjectShape> {
                $crate::stub_host::never()
            }
            fn shape_at(&mut self, _: String) -> wasmtime::Result<object::ObjectShape> {
                $crate::stub_host::never()
            }
            fn get_bytes(&mut self) -> wasmtime::Result<Option<(String, Vec<u8>)>> {
                $crate::stub_host::never()
            }
            fn get_bytes_at(&mut self, _: String) -> wasmtime::Result<Option<(String, Vec<u8>)>> {
                $crate::stub_host::never()
            }
            fn set_bytes(&mut self, _: String, _: Vec<u8>) -> wasmtime::Result<Result<(), types::InvocationError>> {
                $crate::stub_host::never()
            }
            fn set_bytes_at(&mut self, _: String, _: String, _: Vec<u8>) -> wasmtime::Result<Result<(), types::InvocationError>> {
                $crate::stub_host::never()
            }
            fn query(
                &mut self,
                _: String,
                _: Option<String>,
                _: bool,
                _: Option<(String, String)>,
                _: u32,
                _: Option<object::QueryCursor>,
            ) -> wasmtime::Result<object::QueryPage> {
                $crate::stub_host::never()
            }
        }

        impl event::Host for $t {
            fn publish(&mut self, _: String, _: String, _: String) -> wasmtime::Result<Result<(), types::InvocationError>> {
                $crate::stub_host::never()
            }
        }

        impl identity::Host for $t {
            fn subject(&mut self) -> wasmtime::Result<Option<String>> {
                $crate::stub_host::never()
            }
            fn is_anonymous(&mut self) -> wasmtime::Result<bool> {
                $crate::stub_host::never()
            }
            fn roles(&mut self) -> wasmtime::Result<Vec<String>> {
                $crate::stub_host::never()
            }
            fn scopes(&mut self) -> wasmtime::Result<Vec<String>> {
                $crate::stub_host::never()
            }
            fn groups(&mut self) -> wasmtime::Result<Vec<String>> {
                $crate::stub_host::never()
            }
            fn claim(&mut self, _: String) -> wasmtime::Result<Option<String>> {
                $crate::stub_host::never()
            }
            fn invoker(&mut self) -> wasmtime::Result<Option<String>> {
                $crate::stub_host::never()
            }
            fn actor(&mut self) -> wasmtime::Result<Option<String>> {
                $crate::stub_host::never()
            }
        }

        impl llm::Host for $t {
            fn complete(&mut self, _: llm::CompletionRequest) -> wasmtime::Result<Result<llm::Completion, types::InvocationError>> {
                $crate::stub_host::never()
            }
        }
        };
    };
}
#[cfg(not(feature = "compiler"))]
pub(crate) use trap_interfaces;

trap_interfaces!(StubHost);

impl types::Host for StubHost {}

impl host::Host for StubHost {
    fn log(&mut self, _: types::LogLevel, _: String) -> wasmtime::Result<()> {
        never()
    }
}

impl compose::Host for StubHost {
    fn invoke(&mut self, _: String, _: Vec<u8>) -> wasmtime::Result<Result<Vec<u8>, types::InvocationError>> {
        never()
    }
}

/// The linker for the world check: the six host interfaces as typed stubs, and inner WASI as traps.
/// `rest-act:` imports are never stubbed, so a member or version the host lacks fails to link.
#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub fn world_linker(engine: &wasmtime::Engine, component: &wasmtime::component::Component) -> wasmtime::Result<Linker<StubHost>> {
    let mut linker = Linker::<StubHost>::new(engine);
    crate::inner::PluginObjectComposeEventLlm::add_to_linker::<_, wasmtime::component::HasSelf<StubHost>>(&mut linker, |s| s)?;
    stub_wasi(&mut linker, engine, component)?;
    Ok(linker)
}

/// Define every `wasi:` import the component declares as a function that traps, so the component
/// links. Wasmtime's own `define_unknown_imports_as_traps` would also stub unknown `rest-act:`
/// members, which restactd's linker refuses.
pub fn stub_wasi<T: 'static>(
    linker: &mut Linker<T>,
    engine: &wasmtime::Engine,
    component: &wasmtime::component::Component,
) -> wasmtime::Result<()> {
    use wasmtime::component::types::ComponentItem;
    use wasmtime::component::{LinkerInstance, ResourceType};

    fn item<T: 'static>(
        at: &mut LinkerInstance<'_, T>,
        seen: &mut Vec<ResourceType>,
        engine: &wasmtime::Engine,
        parent: &str,
        name: &str,
        it: ComponentItem,
    ) -> wasmtime::Result<()> {
        match it {
            ComponentItem::ComponentFunc(_) => {
                let full = format!("{parent}#{name}");
                at.func_new(name, move |_, _, _, _| Err(wasmtime::Error::msg(format!("wasi import `{full}` is not provided"))))?;
            }
            ComponentItem::Resource(ty) => {
                // The first definition of a resource fixes it; later aliases refer to that one.
                if !seen.contains(&ty) {
                    seen.push(ty);
                    at.resource(name, ResourceType::host::<()>(), |_, _| Ok(()))?;
                }
            }
            ComponentItem::ComponentInstance(inner) => {
                let mut sub = at.instance(name)?;
                for (n, i) in inner.exports(engine) {
                    item(&mut sub, seen, engine, name, n, i.ty)?;
                }
            }
            ComponentItem::Type(_) => {}
            ComponentItem::CoreFunc(_) | ComponentItem::Module(_) | ComponentItem::Component(_) => {
                return Err(wasmtime::Error::msg(format!("wasi import `{parent}#{name}` is not an instance, function or resource")));
            }
        }
        Ok(())
    }

    let mut seen = Vec::new();
    for (name, it) in component.component_type().imports(engine) {
        if name.starts_with("wasi:") {
            item(&mut linker.root(), &mut seen, engine, "", name, it.ty)?;
        }
    }
    Ok(())
}
