//! What features add to a session. Each feature is one file in `features/`
//! that exposes `pub(crate) fn register(&Context) -> Registered`, and one
//! line in the list below. `compose.rs` asks every listed feature once when
//! it puts a session together; nothing else has to change.
//!
//! The contract is in `.superpowers/handover/compose-seam.md`.
use crate::compose::Register;

pub(crate) mod research;

macro_rules! features {
    ($($name:ident,)*) => {
        $(pub(crate) mod $name;)*
        /// Every feature, in the order its tools and commands are offered.
        pub(crate) const ALL: &[(&str, Register)] =
            &[$((stringify!($name), $name::register as Register)),*];
    };
}

features! {
    echo,
    artifacts,
    memory,
    supervision,
    credentials,
    subagents,
    lsp,
    mcp,
    research_install,
    process,
    tmux,
}
