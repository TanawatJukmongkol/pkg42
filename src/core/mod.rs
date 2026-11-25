//! Pure functions only: nothing in this module touches the filesystem, the
//! network, the clock or the environment.
pub mod elf;
pub mod flakeref;
pub mod ldcache;
pub mod lock;
pub mod plan;
pub mod profile;
pub mod refscan;
pub mod sandbox;
pub mod shellenv;
