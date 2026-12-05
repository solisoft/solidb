//! Table library extensions for Lua (Rust-based)

use crate::error::DbError;
use crate::scripting::string_utils::*;
use mlua::Lua;

/// `table.deep_merge`. The other table helpers (keys, values, contains,
/// filter, map, …) are the pure-Lua ones of `stdlib::setup_table_extensions`:
/// Rust versions installed here were replaced by them in every script.
pub fn setup_table_lib_extensions(lua: &Lua) -> Result<(), DbError> {
    let globals = lua.globals();

    let table_lib: mlua::Table = globals
        .get("table")
        .map_err(|e| DbError::InternalError(format!("Failed to get table library: {}", e)))?;

    // table.deep_merge(t1, t2) - Recursive table merging
    let deep_merge_fn = create_deep_merge_function(lua).map_err(|e| {
        DbError::InternalError(format!("Failed to create deep_merge function: {}", e))
    })?;
    table_lib
        .set("deep_merge", deep_merge_fn)
        .map_err(|e| DbError::InternalError(format!("Failed to set table.deep_merge: {}", e)))?;

    Ok(())
}
