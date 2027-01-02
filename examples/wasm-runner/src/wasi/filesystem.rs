//! `wasi:filesystem`: no preopened directory, so no descriptor can exist. Both interfaces are typed
//! from the vendored WIT, so a guest import with another signature fails the link as stock's does.
//! Every method refuses; `get-directories` is empty and `filesystem-error-code` has no code to give.
use wasmtime::component::Resource;

use super::bindings::wasi::filesystem::types::{
    Advice, DescriptorFlags, DescriptorStat, DescriptorType, DirectoryEntry, ErrorCode, MetadataHashValue,
    NewTimestamp, OpenFlags, PathFlags,
};
use super::bindings::wasi::filesystem::{preopens, types};
use super::{refused, Descriptor, DirectoryEntryStream, InertWasi, InputStream, IoError, OutputStream};

const NONE: &str = "there is no filesystem";

impl preopens::Host for InertWasi {
    fn get_directories(&mut self) -> wasmtime::Result<Vec<(Resource<Descriptor>, String)>> {
        Ok(Vec::new())
    }
}

impl types::Host for InertWasi {
    fn filesystem_error_code(&mut self, _: Resource<IoError>) -> wasmtime::Result<Option<ErrorCode>> {
        Ok(None)
    }
}

impl types::HostDirectoryEntryStream for InertWasi {
    fn read_directory_entry(
        &mut self,
        _: Resource<DirectoryEntryStream>,
    ) -> wasmtime::Result<Result<Option<DirectoryEntry>, ErrorCode>> {
        refused(NONE)
    }
    fn drop(&mut self, rep: Resource<DirectoryEntryStream>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

type R<T> = wasmtime::Result<Result<T, ErrorCode>>;
type D = Resource<Descriptor>;

impl types::HostDescriptor for InertWasi {
    fn read_via_stream(&mut self, _: D, _: u64) -> R<Resource<InputStream>> {
        refused(NONE)
    }
    fn write_via_stream(&mut self, _: D, _: u64) -> R<Resource<OutputStream>> {
        refused(NONE)
    }
    fn append_via_stream(&mut self, _: D) -> R<Resource<OutputStream>> {
        refused(NONE)
    }
    fn advise(&mut self, _: D, _: u64, _: u64, _: Advice) -> R<()> {
        refused(NONE)
    }
    fn sync_data(&mut self, _: D) -> R<()> {
        refused(NONE)
    }
    fn get_flags(&mut self, _: D) -> R<DescriptorFlags> {
        refused(NONE)
    }
    fn get_type(&mut self, _: D) -> R<DescriptorType> {
        refused(NONE)
    }
    fn set_size(&mut self, _: D, _: u64) -> R<()> {
        refused(NONE)
    }
    fn set_times(&mut self, _: D, _: NewTimestamp, _: NewTimestamp) -> R<()> {
        refused(NONE)
    }
    fn read(&mut self, _: D, _: u64, _: u64) -> R<(Vec<u8>, bool)> {
        refused(NONE)
    }
    fn write(&mut self, _: D, _: Vec<u8>, _: u64) -> R<u64> {
        refused(NONE)
    }
    fn read_directory(&mut self, _: D) -> R<Resource<DirectoryEntryStream>> {
        refused(NONE)
    }
    fn sync(&mut self, _: D) -> R<()> {
        refused(NONE)
    }
    fn create_directory_at(&mut self, _: D, _: String) -> R<()> {
        refused(NONE)
    }
    fn stat(&mut self, _: D) -> R<DescriptorStat> {
        refused(NONE)
    }
    fn stat_at(&mut self, _: D, _: PathFlags, _: String) -> R<DescriptorStat> {
        refused(NONE)
    }
    fn set_times_at(&mut self, _: D, _: PathFlags, _: String, _: NewTimestamp, _: NewTimestamp) -> R<()> {
        refused(NONE)
    }
    fn link_at(&mut self, _: D, _: PathFlags, _: String, _: D, _: String) -> R<()> {
        refused(NONE)
    }
    fn open_at(&mut self, _: D, _: PathFlags, _: String, _: OpenFlags, _: DescriptorFlags) -> R<D> {
        refused(NONE)
    }
    fn readlink_at(&mut self, _: D, _: String) -> R<String> {
        refused(NONE)
    }
    fn remove_directory_at(&mut self, _: D, _: String) -> R<()> {
        refused(NONE)
    }
    fn rename_at(&mut self, _: D, _: String, _: D, _: String) -> R<()> {
        refused(NONE)
    }
    fn symlink_at(&mut self, _: D, _: String, _: String) -> R<()> {
        refused(NONE)
    }
    fn unlink_file_at(&mut self, _: D, _: String) -> R<()> {
        refused(NONE)
    }
    fn is_same_object(&mut self, _: D, _: D) -> wasmtime::Result<bool> {
        refused(NONE)
    }
    fn metadata_hash(&mut self, _: D) -> R<MetadataHashValue> {
        refused(NONE)
    }
    fn metadata_hash_at(&mut self, _: D, _: PathFlags, _: String) -> R<MetadataHashValue> {
        refused(NONE)
    }
    fn drop(&mut self, rep: D) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}
