//! `wasi:io`: streams that discard or are at end-of-file, pollables that are always ready or wait on
//! the host's clock, and the allocation caps restactd holds them to (`host/src/wasi_limits.rs`).
use wasmtime::component::{Linker, Resource, WasmList};
use wasmtime::{AsContextMut, StoreContextMut};

use super::bindings::wasi::io::{error, poll, streams};
use super::{outer, InertWasi, InputStream, IoError, OutputStream, Pollable, MAX_BLOCKING_WRITE, MAX_POLL_LIST, MAX_STREAM_WRITE};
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
        match self.table.get(&rep)? {
            Pollable::Ready => Ok(true),
            Pollable::Clock(p) => outer::ready(p),
        }
    }
    fn block(&mut self, rep: Resource<Pollable>) -> wasmtime::Result<()> {
        match self.table.get(&rep)? {
            Pollable::Ready => Ok(()),
            Pollable::Clock(p) => outer::block(p),
        }
    }
    fn drop(&mut self, rep: Resource<Pollable>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

/// The indices of the ready pollables. A wait is the host's `poll`, so it ends when the host's does.
fn poll_list(w: &InertWasi, list: &[Resource<Pollable>]) -> wasmtime::Result<Vec<u32>> {
    if list.is_empty() {
        return refused("empty poll list");
    }
    // Copies of one pollable are looked at once, so they answer alike, and a wait is one outer poll.
    let mut ready = Vec::new();
    let mut waits: Vec<(u32, usize)> = Vec::new();
    let mut uniq: Vec<(u32, &outer::Pollable, bool)> = Vec::new();
    for (i, r) in list.iter().enumerate() {
        let i = u32::try_from(i)?;
        let Pollable::Clock(p) = w.table.get(r)? else {
            ready.push(i);
            continue;
        };
        let pos = match uniq.iter().position(|(rep, ..)| *rep == r.rep()) {
            Some(pos) => pos,
            None => {
                uniq.push((r.rep(), p, outer::ready(p)?));
                uniq.len() - 1
            }
        };
        if uniq[pos].2 {
            ready.push(i);
        } else {
            waits.push((i, pos));
        }
    }
    if !ready.is_empty() {
        return Ok(ready);
    }
    let refs: Vec<&outer::Pollable> = uniq.iter().map(|(_, p, _)| *p).collect();
    let mut hit = vec![false; uniq.len()];
    for j in outer::poll(&refs)? {
        *hit.get_mut(usize::try_from(j)?).ok_or_else(|| wasmtime::Error::msg("the host's poll named a pollable not in the list"))? = true;
    }
    Ok(waits.into_iter().filter(|(_, pos)| hit[*pos]).map(|(i, _)| i).collect())
}

impl streams::Host for InertWasi {}

impl streams::HostInputStream for InertWasi {
    fn read(&mut self, _: Resource<InputStream>, _: u64) -> wasmtime::Result<Result<Vec<u8>, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn blocking_read(&mut self, _: Resource<InputStream>, _: u64) -> wasmtime::Result<Result<Vec<u8>, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn skip(&mut self, _: Resource<InputStream>, _: u64) -> wasmtime::Result<Result<u64, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn blocking_skip(&mut self, _: Resource<InputStream>, _: u64) -> wasmtime::Result<Result<u64, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn subscribe(&mut self, _: Resource<InputStream>) -> wasmtime::Result<Resource<Pollable>> {
        Ok(self.table.push(Pollable::Ready)?)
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
    fn subscribe(&mut self, _: Resource<OutputStream>) -> wasmtime::Result<Resource<Pollable>> {
        Ok(self.table.push(Pollable::Ready)?)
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
    fn splice(&mut self, _: Resource<OutputStream>, _: Resource<InputStream>, _: u64) -> wasmtime::Result<Result<u64, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn blocking_splice(&mut self, _: Resource<OutputStream>, _: Resource<InputStream>, _: u64) -> wasmtime::Result<Result<u64, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn drop(&mut self, rep: Resource<OutputStream>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

/// Re-define the calls whose argument is a guest-sized list so the length is checked before the list is
/// lifted into the runner's own memory; the typed trait methods above would lift it first.
pub fn shadow_list_calls<T: 'static>(linker: &mut Linker<T>, get: fn(&mut T) -> &mut InertWasi) -> wasmtime::Result<()> {
    linker.allow_shadowing(true);
    let mut streams = linker.instance(&format!("wasi:io/streams@{VERSION}"))?;
    streams.func_wrap(
        "[method]output-stream.write",
        |c: StoreContextMut<'_, T>, (_, list): (Resource<OutputStream>, WasmList<u8>)| -> wasmtime::Result<(Result<(), streams::StreamError>,)> {
            let _ = c;
            over("output-stream.write", list.len() as u64, MAX_STREAM_WRITE)?;
            Ok((Ok(()),))
        },
    )?;
    streams.func_wrap(
        "[method]output-stream.blocking-write-and-flush",
        |c: StoreContextMut<'_, T>, (_, list): (Resource<OutputStream>, WasmList<u8>)| -> wasmtime::Result<(Result<(), streams::StreamError>,)> {
            let _ = c;
            over("output-stream.blocking-write-and-flush", list.len() as u64, MAX_BLOCKING_WRITE)?;
            Ok((Ok(()),))
        },
    )?;
    let mut polls = linker.instance(&format!("wasi:io/poll@{VERSION}"))?;
    polls.func_wrap(
        "poll",
        move |mut c: StoreContextMut<'_, T>, (list,): (WasmList<Resource<Pollable>>,)| -> wasmtime::Result<(Vec<u32>,)> {
            if list.len() > MAX_POLL_LIST {
                return refused(format!("poll of {} pollables exceeds limit {MAX_POLL_LIST}", list.len()));
            }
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
