//! Built-in Model provider adapters (ADRs 0012, 0065 and 0129): each fills
//! only its request mapping, response mapping and failure translation point,
//! leaving retries and Usage to [`crate::driver::ModelDriver`].

pub mod openai_compatible;
