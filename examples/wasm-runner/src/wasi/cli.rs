use wasmtime::component::Resource;

use super::bindings::wasi::cli::{
    environment, exit, stderr, stdin, stdout, terminal_input, terminal_output, terminal_stderr, terminal_stdin,
    terminal_stdout,
};
use super::{InertWasi, InputStream, OutputStream, Terminal};

impl environment::Host for InertWasi {
    fn get_environment(&mut self) -> wasmtime::Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }
    fn get_arguments(&mut self) -> wasmtime::Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn initial_cwd(&mut self) -> wasmtime::Result<Option<String>> {
        Ok(None)
    }
}

impl exit::Host for InertWasi {
    // restactd's wasmtime-wasi answers an exit as an `I32Exit` error, so the verb traps with this text.
    fn exit(&mut self, status: Result<(), ()>) -> wasmtime::Result<()> {
        super::refused(format!("Exited with i32 exit status {}", i32::from(status.is_err())))
    }
    fn exit_with_code(&mut self, code: u8) -> wasmtime::Result<()> {
        super::refused(format!("Exited with i32 exit status {code}"))
    }
}

impl stdin::Host for InertWasi {
    fn get_stdin(&mut self) -> wasmtime::Result<Resource<InputStream>> {
        Ok(self.table.push(InputStream)?)
    }
}

impl stdout::Host for InertWasi {
    fn get_stdout(&mut self) -> wasmtime::Result<Resource<OutputStream>> {
        Ok(self.table.push(OutputStream)?)
    }
}

impl stderr::Host for InertWasi {
    fn get_stderr(&mut self) -> wasmtime::Result<Resource<OutputStream>> {
        Ok(self.table.push(OutputStream)?)
    }
}

impl terminal_input::Host for InertWasi {}
impl terminal_output::Host for InertWasi {}

impl terminal_input::HostTerminalInput for InertWasi {
    fn drop(&mut self, rep: Resource<Terminal>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

impl terminal_output::HostTerminalOutput for InertWasi {
    fn drop(&mut self, rep: Resource<Terminal>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

impl terminal_stdin::Host for InertWasi {
    fn get_terminal_stdin(&mut self) -> wasmtime::Result<Option<Resource<Terminal>>> {
        Ok(None)
    }
}

impl terminal_stdout::Host for InertWasi {
    fn get_terminal_stdout(&mut self) -> wasmtime::Result<Option<Resource<Terminal>>> {
        Ok(None)
    }
}

impl terminal_stderr::Host for InertWasi {
    fn get_terminal_stderr(&mut self) -> wasmtime::Result<Option<Resource<Terminal>>> {
        Ok(None)
    }
}
