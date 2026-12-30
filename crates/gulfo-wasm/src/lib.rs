//! Gulfo for web pages: `gulfo-browse` compiled to WebAssembly, with what a map needs of
//! grids, styles and files' insides.
//!
//! `session` holds the work, in plain Rust that is tested natively. `web` binds it to
//! JavaScript; `@gulfo/client` (explorer/packages/client) runs that in a worker and gives it
//! a TypeScript API, which is what pages use.
//!
//! Gulfo's reads are synchronous and a page's requests aren't. The page's `fetch` function
//! therefore answers "not yet" to a request it hasn't sent; the call then fails, the client
//! fetches everything that was missing at once, and makes the call again. So nothing here may
//! keep a result made from a failed read.

pub mod session;
#[cfg(target_arch = "wasm32")]
mod web;
