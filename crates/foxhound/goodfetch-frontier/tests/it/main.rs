//! `goodfetch-frontier` through its public interface, in a process of its
//! own: the Frontier at scale (ADR 0134), and the Scope's seeds within
//! the Run state's memory budget (#2169), measured by the process's own
//! allocator.

#[global_allocator]
static ALLOCATOR: goodfetch_engine::heap::Counting<std::alloc::System> =
    goodfetch_engine::heap::Counting::new(std::alloc::System);

mod at_scale;
mod seeds_in_memory;
