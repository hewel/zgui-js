//! Closed fixture preflight; providers share the production service boundary.
use std::path::Path;
pub(crate) use crate::assets::fixture::FixtureDefinition;
use crate::bounded_fs;
use super::{Error, output::digest, schema_read_error};

const MAX_INPUT_BYTES: u64 = 1024 * 1024;

#[derive(Debug)]
pub struct LoadedFixture {
    pub id: String,
    /// Exact input bytes, including whitespace, for the saved run inputs.
    pub original: Vec<u8>,
    pub digest: String,
    pub definition: FixtureDefinition,
}


pub fn load(path: &Path) -> Result<LoadedFixture, Error> {
    let original = bounded_fs::read_input(path, MAX_INPUT_BYTES)
        .map_err(|error| schema_read_error("fixture", path, error))?;
    let definition = parse(&original)?;
    let id = definition.id.clone();
    let digest = digest(&original);
    Ok(LoadedFixture { id, original, digest, definition })
}

fn parse(bytes: &[u8]) -> Result<FixtureDefinition, Error> {
    let fixture: FixtureDefinition = serde_json::from_slice(bytes)
        .map_err(|error| invalid(format!("invalid fixture: {error}")))?;
    fixture.validate().map_err(invalid)?;
    Ok(fixture)
}

fn invalid(message: impl Into<String>) -> Error { Error::new("E_SCHEMA", 2, message) }
