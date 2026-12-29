// The bulk-operation items the Node and workerd drivers run: each is one fixture of the harness's `calibration_shapes::bulk`,
// exported by `calibrate_export_inputs`, run under the inner memory cap (limits.max_inner_memory of wasm-runner.json, 512 MiB).
export const BULK_FIXTURES = [
  { name: 'fill_512mib', file: 'bulk-fill.wasm', capMiB: 512 },
  { name: 'copy_512mib', file: 'bulk-copy.wasm', capMiB: 512 },
  { name: 'grow_to_512mib', file: 'bulk-grow.wasm', capMiB: 512 },
  { name: 'instantiate_512mib', file: 'bulk-instantiate.wasm', capMiB: 512 },
];
// Samples of each item in one run; its time is the quickest.
export const BULK_REPEATS = 5;
