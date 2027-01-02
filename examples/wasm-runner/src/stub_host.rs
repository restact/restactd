//! `StubHost`: the compiler build's implementation of every host interface. Nothing ever calls it;
//! it exists so the world check links the same typed definitions the runtime build does, and so an
//! additive change to `wit/` breaks this build until it is accounted for.
use wasmtime::component::Linker;

use crate::inner::rest_act::plugin::{compose, host, request, response, types};

pub struct StubHost {
    pub wasi: crate::wasi::InertWasi,
}

pub(crate) fn never<T>() -> wasmtime::Result<T> {
    Err(wasmtime::Error::msg("this runner does not provide that interface"))
}

/// Implements `object`, `event`, `identity` and `llm` for `$t` as traps.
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
                fn set(
                    &mut self,
                    _: String,
                    _: object::PropertyValue,
                ) -> wasmtime::Result<Result<(), types::InvocationError>> {
                    $crate::stub_host::never()
                }
                fn get_at(&mut self, _: String, _: String) -> wasmtime::Result<Option<object::PropertyValue>> {
                    $crate::stub_host::never()
                }
                fn get_many_at(
                    &mut self,
                    _: String,
                    _: Vec<String>,
                ) -> wasmtime::Result<Vec<(String, object::PropertyValue)>> {
                    $crate::stub_host::never()
                }
                fn set_at(
                    &mut self,
                    _: String,
                    _: String,
                    _: object::PropertyValue,
                ) -> wasmtime::Result<Result<(), types::InvocationError>> {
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
                fn update_at(
                    &mut self,
                    _: String,
                    _: String,
                    _: object::PropertyValue,
                ) -> wasmtime::Result<Result<(), types::InvocationError>> {
                    $crate::stub_host::never()
                }
                fn update_at_if(
                    &mut self,
                    _: String,
                    _: String,
                    _: object::PropertyValue,
                    _: Option<object::PropertyValue>,
                    _: Option<String>,
                ) -> wasmtime::Result<Result<(), types::InvocationError>> {
                    $crate::stub_host::never()
                }
                fn remove(&mut self, _: String) -> wasmtime::Result<Result<(), types::InvocationError>> {
                    $crate::stub_host::never()
                }
                fn remove_at(&mut self, _: String, _: String) -> wasmtime::Result<Result<(), types::InvocationError>> {
                    $crate::stub_host::never()
                }
                fn remove_at_if(
                    &mut self,
                    _: String,
                    _: String,
                    _: Option<object::PropertyValue>,
                    _: Option<String>,
                ) -> wasmtime::Result<Result<(), types::InvocationError>> {
                    $crate::stub_host::never()
                }
                fn delete(&mut self) -> wasmtime::Result<Result<(), types::InvocationError>> {
                    $crate::stub_host::never()
                }
                fn delete_at(&mut self, _: String) -> wasmtime::Result<Result<(), types::InvocationError>> {
                    $crate::stub_host::never()
                }
                fn remove_bytes(&mut self) -> wasmtime::Result<Result<(), types::InvocationError>> {
                    $crate::stub_host::never()
                }
                fn remove_bytes_at(&mut self, _: String) -> wasmtime::Result<Result<(), types::InvocationError>> {
                    $crate::stub_host::never()
                }
                fn set_subject(&mut self, _: String) -> wasmtime::Result<Result<(), types::InvocationError>> {
                    $crate::stub_host::never()
                }
                fn set_subject_at(
                    &mut self,
                    _: String,
                    _: String,
                ) -> wasmtime::Result<Result<(), types::InvocationError>> {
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
                fn set_bytes_at(
                    &mut self,
                    _: String,
                    _: String,
                    _: Vec<u8>,
                ) -> wasmtime::Result<Result<(), types::InvocationError>> {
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
                fn query_select(
                    &mut self,
                    _: String,
                    _: Option<String>,
                    _: bool,
                    _: Option<(String, String)>,
                    _: u32,
                    _: Option<object::QueryCursor>,
                    _: Vec<String>,
                ) -> wasmtime::Result<object::QueryPage> {
                    $crate::stub_host::never()
                }
            }

            impl event::Host for $t {
                fn publish(
                    &mut self,
                    _: String,
                    _: String,
                    _: String,
                ) -> wasmtime::Result<Result<(), types::InvocationError>> {
                    $crate::stub_host::never()
                }
                fn publish_ephemeral(
                    &mut self,
                    _: String,
                    _: String,
                    _: String,
                ) -> wasmtime::Result<Result<(), types::InvocationError>> {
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
                fn subject_kind(&mut self) -> wasmtime::Result<identity::SubjectForm> {
                    $crate::stub_host::never()
                }
            }

            impl llm::Host for $t {
                fn complete(
                    &mut self,
                    _: llm::CompletionRequest,
                ) -> wasmtime::Result<Result<llm::Completion, types::InvocationError>> {
                    $crate::stub_host::never()
                }
            }
        };
    };
}
trap_interfaces!(StubHost);

impl types::Host for StubHost {}

impl host::Host for StubHost {
    fn log(&mut self, _: types::LogLevel, _: String) -> wasmtime::Result<()> {
        never()
    }
    fn api_root(&mut self) -> wasmtime::Result<String> {
        never()
    }
}

impl compose::Host for StubHost {
    fn invoke(&mut self, _: String, _: Vec<u8>) -> wasmtime::Result<Result<Vec<u8>, types::InvocationError>> {
        never()
    }
    fn invoke_limited(
        &mut self,
        _: String,
        _: Vec<u8>,
        _: compose::CallLimits,
    ) -> wasmtime::Result<Result<Vec<u8>, types::InvocationError>> {
        never()
    }
}

impl request::Host for StubHost {
    fn method(&mut self) -> wasmtime::Result<String> {
        never()
    }
    fn header(&mut self, _: String) -> wasmtime::Result<Result<Option<String>, types::InvocationError>> {
        never()
    }
    fn query(&mut self, _: String) -> wasmtime::Result<Result<Option<String>, types::InvocationError>> {
        never()
    }
    fn query_all(&mut self, _: String) -> wasmtime::Result<Result<Vec<String>, types::InvocationError>> {
        never()
    }
}

impl response::Host for StubHost {
    fn set_status(&mut self, _: u16) -> wasmtime::Result<Result<(), types::InvocationError>> {
        never()
    }
    fn set_header(&mut self, _: String, _: String) -> wasmtime::Result<Result<(), types::InvocationError>> {
        never()
    }
    fn set_content_type(&mut self, _: String) -> wasmtime::Result<Result<(), types::InvocationError>> {
        never()
    }
}

/// The linker for the world check: the eight host interfaces as typed stubs, and the inner WASI the
/// runtime build links. `rest-act:` imports are never stubbed, so a member or version the host lacks
/// fails to link.
pub fn world_linker(engine: &wasmtime::Engine) -> wasmtime::Result<Linker<StubHost>> {
    let mut linker = Linker::<StubHost>::new(engine);
    crate::inner::PluginObjectComposeEventLlmHttpHandler::add_to_linker::<_, wasmtime::component::HasSelf<StubHost>>(
        &mut linker,
        |s| s,
    )?;
    crate::wasi::add_to_linker(&mut linker, |s: &mut StubHost| &mut s.wasi)?;
    Ok(linker)
}
