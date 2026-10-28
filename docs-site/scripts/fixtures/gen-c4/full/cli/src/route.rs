//! Safe route builder.

// Qualified paths only: five references, an arrow only when W is at most 5.
fn x() {
    crate::host::build();
    crate::host::build();
    crate::host::build();
    crate::host::build();
    crate::host::build();
}
