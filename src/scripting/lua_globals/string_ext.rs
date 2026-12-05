//! String library extensions for Lua

use crate::error::DbError;
use crate::scripting::internal;
use crate::scripting::string_utils::*;
use mlua::Lua;

/// Safe regex function with DoS protection
fn safe_regex(pattern: &str) -> Result<regex::Regex, String> {
    // Limit pattern length
    if pattern.len() > 1000 {
        return Err("Pattern too long".to_string());
    }

    // Compile with size limit
    regex::RegexBuilder::new(pattern)
        .size_limit(1024 * 1024) // 1MB compiled size limit
        .dfa_size_limit(1024 * 1024)
        .build()
        .map_err(|e| e.to_string())
}

/// Setup string library extensions (regex, slugify, etc.)
pub fn setup_string_extensions(lua: &Lua) -> Result<(), DbError> {
    let globals = lua.globals();

    let string_table: mlua::Table = globals
        .get("string")
        .map_err(internal("Failed to get string table"))?;

    // string.regex(subject, pattern) - Use safe_regex to prevent DoS
    let regex_fn = lua
        .create_function(|_, (s, pattern): (String, String)| {
            let re = safe_regex(&pattern).map_err(mlua::Error::RuntimeError)?;
            Ok(re.is_match(&s))
        })
        .map_err(internal("Failed to create regex function"))?;
    string_table
        .set("regex", regex_fn)
        .map_err(internal("Failed to set string.regex"))?;

    // string.regex_replace(subject, pattern, replacement) - Use safe_regex to prevent DoS
    let regex_replace_fn = lua
        .create_function(|_, (s, pattern, replacement): (String, String, String)| {
            let re = safe_regex(&pattern).map_err(mlua::Error::RuntimeError)?;
            Ok(re.replace_all(&s, replacement.as_str()).to_string())
        })
        .map_err(internal("Failed to create regex_replace function"))?;
    string_table
        .set("regex_replace", regex_replace_fn)
        .map_err(internal("Failed to set string.regex_replace"))?;

    // string.slugify(text) - URL-friendly strings
    let slugify_fn =
        create_slugify_function(lua).map_err(internal("Failed to create slugify function"))?;
    string_table
        .set("slugify", slugify_fn)
        .map_err(internal("Failed to set string.slugify"))?;

    // string.truncate(text, length, suffix) - Text truncation
    let truncate_fn =
        create_truncate_function(lua).map_err(internal("Failed to create truncate function"))?;
    string_table
        .set("truncate", truncate_fn)
        .map_err(internal("Failed to set string.truncate"))?;

    // string.template(template, vars) - String interpolation with {{var}} syntax
    let template_fn =
        create_template_function(lua).map_err(internal("Failed to create template function"))?;
    string_table
        .set("template", template_fn)
        .map_err(internal("Failed to set string.template"))?;

    // string.split(text, delimiter) - Split string into array
    let split_fn =
        create_split_function(lua).map_err(internal("Failed to create split function"))?;
    string_table
        .set("split", split_fn)
        .map_err(internal("Failed to set string.split"))?;

    // string.trim(text) - Trim whitespace
    let trim_fn = create_trim_function(lua).map_err(internal("Failed to create trim function"))?;
    string_table
        .set("trim", trim_fn)
        .map_err(internal("Failed to set string.trim"))?;

    // string.pad_left(text, length, char) - Left pad string
    let pad_left_fn =
        create_pad_left_function(lua).map_err(internal("Failed to create pad_left function"))?;
    string_table
        .set("pad_left", pad_left_fn)
        .map_err(internal("Failed to set string.pad_left"))?;

    // string.pad_right(text, length, char) - Right pad string
    let pad_right_fn =
        create_pad_right_function(lua).map_err(internal("Failed to create pad_right function"))?;
    string_table
        .set("pad_right", pad_right_fn)
        .map_err(internal("Failed to set string.pad_right"))?;

    // string.capitalize(text) - Capitalize first letter
    let capitalize_fn = create_capitalize_function(lua)
        .map_err(internal("Failed to create capitalize function"))?;
    string_table
        .set("capitalize", capitalize_fn)
        .map_err(internal("Failed to set string.capitalize"))?;

    // string.title_case(text) - Title case (capitalize each word)
    let title_case_fn = create_title_case_function(lua)
        .map_err(internal("Failed to create title_case function"))?;
    string_table
        .set("title_case", title_case_fn)
        .map_err(internal("Failed to set string.title_case"))?;

    Ok(())
}
