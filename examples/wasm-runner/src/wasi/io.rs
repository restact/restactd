//! `wasi:io`: streams that discard or are at end-of-file, pollables that are always ready or wait on
//! the host's clock, and the allocation caps restactd holds them to (`host/src/wasi_limits.rs`).
use std::collections::BTreeMap;

use wasmtime::component::{Linker, Resource, WasmList};
use wasmtime::{AsContextMut, StoreContextMut};

use super::bindings::wasi::io::{error, poll, streams};
use super::{
    outer, Deadline, InertWasi, InputStream, IoError, OutputStream, Pollable, MAX_BLOCKING_WRITE, MAX_POLL_LIST,
    MAX_STREAM_WRITE,
};
use super::{refused, VERSION};

type Written = wasmtime::Result<Result<(), streams::StreamError>>;

impl error::Host for InertWasi {}

impl error::HostError for InertWasi {
    fn to_debug_string(&mut self, _: Resource<IoError>) -> wasmtime::Result<String> {
        super::refused("no such value exists")
    }
    fn drop(&mut self, rep: Resource<IoError>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

impl poll::Host for InertWasi {
    fn poll(&mut self, list: Vec<Resource<Pollable>>) -> wasmtime::Result<Vec<u32>> {
        poll_list(self, &list)
    }
}

impl poll::HostPollable for InertWasi {
    fn ready(&mut self, rep: Resource<Pollable>) -> wasmtime::Result<bool> {
        self.look(&rep)
    }
    fn block(&mut self, rep: Resource<Pollable>) -> wasmtime::Result<()> {
        match self.table.get_mut(&rep)? {
            Pollable::Ready { .. } => Ok(()),
            // A zero duration is up after its first look, which is all a block on it waits for.
            Pollable::Clock { zero: true, yielded, .. } => {
                *yielded = true;
                Ok(())
            }
            Pollable::Clock { wait, .. } => outer::block(wait),
        }
    }
    fn drop(&mut self, rep: Resource<Pollable>) -> wasmtime::Result<()> {
        if let Pollable::Clock { parent, .. } = self.table.delete(rep)? {
            self.table.delete(Resource::<Deadline>::new_own(parent))?;
        }
        Ok(())
    }
}

/// The indices of the ready pollables, grouped by parent in table order as stock answers them. A wait
/// is the host's `poll`, so it ends when the host's does.
fn poll_list(w: &mut InertWasi, list: &[Resource<Pollable>]) -> wasmtime::Result<Vec<u32>> {
    if list.is_empty() {
        return refused("empty poll list");
    }
    let mut groups: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (i, r) in list.iter().enumerate() {
        let (Pollable::Ready { parent } | Pollable::Clock { parent, .. }) = w.table.get(r)?;
        groups.entry(*parent).or_default().push(u32::try_from(i)?);
    }
    let groups: Vec<Vec<u32>> = groups.into_values().collect();
    let mut yielded = false;
    for _ in 0..2 {
        let mut ready = Vec::new();
        for g in &groups {
            let first = &list[g[0] as usize];
            if w.look(first)? {
                ready.extend_from_slice(g);
            } else if matches!(w.table.get(first)?, Pollable::Clock { zero: true, .. }) {
                yielded = true;
            }
        }
        if !ready.is_empty() {
            return Ok(ready);
        }
        if !yielded {
            break;
        }
    }
    let mut waits: Vec<&outer::Pollable> = Vec::new();
    for g in &groups {
        if let Pollable::Clock { wait, .. } = w.table.get(&list[g[0] as usize])? {
            waits.push(wait);
        }
    }
    // `j` indexes `waits` but is used on `groups`: every group left here is a clock, a stream being
    // ready on the first pass and a zero on the second.
    debug_assert_eq!(waits.len(), groups.len());
    let mut out = Vec::new();
    for j in outer::poll(&waits)? {
        out.extend_from_slice(
            groups
                .get(usize::try_from(j)?)
                .ok_or_else(|| wasmtime::Error::msg("the host's poll named a pollable not in the list"))?,
        );
    }
    Ok(out)
}

impl streams::Host for InertWasi {}

impl streams::HostInputStream for InertWasi {
    fn read(&mut self, _: Resource<InputStream>, _: u64) -> wasmtime::Result<Result<Vec<u8>, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn blocking_read(
        &mut self,
        _: Resource<InputStream>,
        _: u64,
    ) -> wasmtime::Result<Result<Vec<u8>, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn skip(&mut self, _: Resource<InputStream>, _: u64) -> wasmtime::Result<Result<u64, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn blocking_skip(
        &mut self,
        _: Resource<InputStream>,
        _: u64,
    ) -> wasmtime::Result<Result<u64, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn subscribe(&mut self, rep: Resource<InputStream>) -> wasmtime::Result<Resource<Pollable>> {
        self.subscribe_stream(&rep)
    }
    fn drop(&mut self, rep: Resource<InputStream>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

fn over(what: &str, n: u64, max: usize) -> wasmtime::Result<()> {
    if n > max as u64 {
        return refused(format!("{what} of {n} bytes exceeds limit {max}"));
    }
    Ok(())
}

impl streams::HostOutputStream for InertWasi {
    fn check_write(&mut self, _: Resource<OutputStream>) -> wasmtime::Result<Result<u64, streams::StreamError>> {
        Ok(Ok(MAX_STREAM_WRITE as u64))
    }
    fn write(&mut self, _: Resource<OutputStream>, bytes: Vec<u8>) -> Written {
        over("output-stream.write", bytes.len() as u64, MAX_STREAM_WRITE)?;
        Ok(Ok(()))
    }
    fn blocking_write_and_flush(&mut self, _: Resource<OutputStream>, bytes: Vec<u8>) -> Written {
        over("output-stream.blocking-write-and-flush", bytes.len() as u64, MAX_BLOCKING_WRITE)?;
        Ok(Ok(()))
    }
    fn flush(&mut self, _: Resource<OutputStream>) -> Written {
        Ok(Ok(()))
    }
    fn blocking_flush(&mut self, _: Resource<OutputStream>) -> Written {
        Ok(Ok(()))
    }
    fn subscribe(&mut self, rep: Resource<OutputStream>) -> wasmtime::Result<Resource<Pollable>> {
        self.subscribe_stream(&rep)
    }
    fn write_zeroes(&mut self, _: Resource<OutputStream>, len: u64) -> Written {
        over("output-stream.write-zeroes", len, MAX_STREAM_WRITE)?;
        Ok(Ok(()))
    }
    fn blocking_write_zeroes_and_flush(&mut self, _: Resource<OutputStream>, len: u64) -> Written {
        over("output-stream.blocking-write-zeroes-and-flush", len, MAX_BLOCKING_WRITE)?;
        Ok(Ok(()))
    }
    // The only input stream is at end-of-file, so a splice from it has nothing to move.
    fn splice(
        &mut self,
        _: Resource<OutputStream>,
        _: Resource<InputStream>,
        len: u64,
    ) -> wasmtime::Result<Result<u64, streams::StreamError>> {
        Ok(if len == 0 { Ok(0) } else { Err(streams::StreamError::Closed) })
    }
    fn blocking_splice(
        &mut self,
        _: Resource<OutputStream>,
        _: Resource<InputStream>,
        len: u64,
    ) -> wasmtime::Result<Result<u64, streams::StreamError>> {
        Ok(if len == 0 { Ok(0) } else { Err(streams::StreamError::Closed) })
    }
    fn drop(&mut self, rep: Resource<OutputStream>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

/// Re-define the calls whose argument is a guest-sized list so the length is checked before the list is
/// lifted into the runner's own memory; the typed trait methods above would lift it first.
pub fn shadow_list_calls<T: 'static>(
    linker: &mut Linker<T>,
    get: fn(&mut T) -> &mut InertWasi,
) -> wasmtime::Result<()> {
    linker.allow_shadowing(true);
    let mut streams = linker.instance(&format!("wasi:io/streams@{VERSION}"))?;
    streams.func_wrap(
        "[method]output-stream.write",
        |c: StoreContextMut<'_, T>,
         (_, list): (Resource<OutputStream>, WasmList<u8>)|
         -> wasmtime::Result<(Result<(), streams::StreamError>,)> {
            let _ = c;
            over("output-stream.write", list.len() as u64, MAX_STREAM_WRITE)?;
            Ok((Ok(()),))
        },
    )?;
    streams.func_wrap(
        "[method]output-stream.blocking-write-and-flush",
        |c: StoreContextMut<'_, T>,
         (_, list): (Resource<OutputStream>, WasmList<u8>)|
         -> wasmtime::Result<(Result<(), streams::StreamError>,)> {
            let _ = c;
            over("output-stream.blocking-write-and-flush", list.len() as u64, MAX_BLOCKING_WRITE)?;
            Ok((Ok(()),))
        },
    )?;
    let mut polls = linker.instance(&format!("wasi:io/poll@{VERSION}"))?;
    polls.func_wrap(
        "poll",
        move |mut c: StoreContextMut<'_, T>,
              (list,): (WasmList<Resource<Pollable>>,)|
              -> wasmtime::Result<(Vec<u32>,)> {
            poll_cap(list.len())?;
            let mut v = Vec::with_capacity(list.len());
            for p in list.iter(c.as_context_mut())? {
                v.push(p?);
            }
            Ok((poll_list(get(c.data_mut()), &v)?,))
        },
    )?;
    linker.allow_shadowing(false);
    Ok(())
}

/// The poll list's cap, checked before the list is lifted: the stock lift reserves the whole list
/// first, and each lent copy counts against the handle cap only as it is lifted.
fn poll_cap(len: usize) -> wasmtime::Result<()> {
    if len > MAX_POLL_LIST {
        return refused(format!("poll of {len} pollables exceeds limit {MAX_POLL_LIST}"));
    }
    Ok(())
}

#[cfg(all(test, not(feature = "compiler")))]
mod tests {
    use super::*;
    use crate::wasi::bindings::wasi::clocks::monotonic_clock::Host;

    // The runner decides the first look at a zero duration itself, so an outer host that answers
    // every pollable as ready cannot make one ready early.
    #[test]
    fn a_zero_duration_is_not_ready_on_its_first_look_whatever_the_host_answers() {
        let mut w = InertWasi::new();
        let zero = w.subscribe_duration(0).unwrap();
        let timed = w.subscribe_duration(5).unwrap();
        assert!(w.look(&timed).unwrap(), "the fake host answers a timed pollable as ready");
        assert!(!w.look(&zero).unwrap(), "first look");
        assert!(w.look(&zero).unwrap(), "second look");
        let fresh = w.subscribe_duration(0).unwrap();
        let stream = w.table.push(InputStream).unwrap();
        let ready = w.subscribe_stream(&stream).unwrap();
        let one = |r: &Resource<Pollable>| Resource::<Pollable>::new_borrow(r.rep());
        assert_eq!(poll_list(&mut w, &[one(&fresh), one(&ready)]).unwrap(), [1], "only the ready one answers");
        assert_eq!(
            poll_list(&mut w, &[one(&fresh)]).unwrap(),
            [0],
            "a zero that has yielded is ready on the next poll"
        );
    }

    // A pair run cannot tell this refusal from the handle cap's, which the lift reaches at the same
    // length, so the cap is pinned here.
    #[test]
    fn the_poll_list_cap_serves_its_length_and_refuses_one_more() {
        assert!(poll_cap(MAX_POLL_LIST).is_ok());
        let e = poll_cap(MAX_POLL_LIST + 1).unwrap_err();
        assert_eq!(e.to_string(), format!("poll of {} pollables exceeds limit {MAX_POLL_LIST}", MAX_POLL_LIST + 1));
    }
}
