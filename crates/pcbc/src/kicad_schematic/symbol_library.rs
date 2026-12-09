//! Project-local library of evaluated Zener symbols. A materialized library
//! also works for split/inherited definitions and needs no dependency cache
//! paths in the persisted KiCad project.
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};

use anyhow::{Context, Result, bail};
use pcb_kicad_sch::{SchDocument, SchItem, SymbolDefinition};
use pcb_sch::{AttributeValue, InstanceKind, Schematic};
use pcb_sexpr::{
    Sexpr,
    formatter::{FormatMode, format_tree},
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{PendingWrite, project_schematic_path, read_project_file};

const NICKNAME: &str = "ZenerGenerated";
const FILE: &str = "zener-generated.kicad_sym";
const URI: &str = "${KIPRJMOD}/zener-generated.kicad_sym";
const GENERATOR: &str = "zener_generated_symbol_library";
const RAW: &str = "__symbol_value";
const SOURCE: &str = "symbol_path";

#[derive(Default)]
pub(super) struct SymbolLibrary {
    definitions: BTreeMap<String, SymbolDefinition>,
}

impl SymbolLibrary {
    /// Qualify the evaluated definitions for schematic reconciliation only.
    /// The original netlist (including all PCB identities) remains untouched.
    pub(super) fn prepare(netlist: &Schematic) -> Result<(Schematic, Self)> {
        let mut linked = netlist.clone();
        let mut library = Self::default();
        for instance in linked.instances.values_mut() {
            if instance.kind == InstanceKind::Component {
                library.attributes(&mut instance.attributes, &netlist.symbols)?;
            }
            if instance.kind == InstanceKind::Module
                && let Some(AttributeValue::Json(signature)) =
                    instance.attributes.get_mut("__signature")
                && let Some(parameters) = signature.get_mut("parameters").and_then(Value::as_array_mut)
            {
                for parameter in parameters {
                    if parameter.get("is_config").and_then(Value::as_bool) != Some(false) {
                        continue;
                    }
                    for key in ["value", "default_value"] {
                        if let Some(value) = parameter.get_mut(key) {
                            library.signature_value(value, &netlist.symbols)?;
                        }
                    }
                }
            }
        }
        for net in linked.nets.values_mut() {
            library.attributes(&mut net.properties, &netlist.symbols)?;
        }
        Ok((linked, library))
    }

    fn attributes(
        &mut self, attrs: &mut HashMap<String, AttributeValue>, symbols: &HashMap<String, String>,
    ) -> Result<()> {
        let path = attrs.get(SOURCE).and_then(AttributeValue::string);
        let raw = match attrs.get(RAW) {
            Some(value) => value.string(),
            None => path.and_then(|path| symbols.get(path).map(String::as_str)),
        };
        if let Some(raw) = raw {
            let linked = self.qualify(raw, path)?;
            attrs.insert(RAW.into(), AttributeValue::String(linked));
        }
        Ok(())
    }

    fn signature_value(&mut self, value: &mut Value, symbols: &HashMap<String, String>) -> Result<()> {
        if value.get("Net").and_then(|net| net.get("kind")).and_then(Value::as_str)
            == Some("NotConnected")
        {
            return Ok(());
        }
        if let Some(properties) = value.get_mut("Net")
            .and_then(|net| net.get_mut("properties")).and_then(Value::as_object_mut)
        {
            let path = properties.get(SOURCE).and_then(Value::as_str);
            let raw = match properties.get(RAW) {
                Some(raw) => raw.as_str(),
                None => path.and_then(|path| symbols.get(path).map(String::as_str)),
            };
            if let Some(raw) = raw {
                let linked = self.qualify(raw, path)?;
                properties.insert(RAW.into(), Value::String(linked));
            }
        } else if let Some(fields) = value.get_mut("Interface")
            .and_then(|interface| interface.get_mut("fields")).and_then(Value::as_object_mut)
        {
            for field in fields.values_mut() {
                self.signature_value(field, symbols)?;
            }
        }
        Ok(())
    }

    fn qualify(&mut self, raw: &str, source: Option<&str>) -> Result<String> {
        let definition = SymbolDefinition::from_kicad_symbol_sexpr(raw)?;
        // Explicit library IDs are not ours to redefine.
        if definition.lib_id.contains(':') {
            return Ok(raw.to_owned());
        }
        // Stable across checkout locations and source edits; inline definitions
        // without provenance are content-addressed instead.
        let mut identity = match source {
            Some(uri) => format!("source\0{uri}\0{}", definition.lib_id),
            None => format!("inline\0{}", format_tree(&definition.sexpr, FormatMode::Normal)),
        };
        // A net symbol is a creation preference, not managed identity. When
        // its definition changes, retain the old library entry for placed
        // power symbols rather than invalidating their existing caches.
        if definition.sexpr.find_list("power").is_some() {
            identity.push('\0');
            identity.push_str(&format_tree(&definition.sexpr, FormatMode::Normal));
        }
        let digest = hex::encode(Sha256::digest(identity.as_bytes()));
        let name = format!("{}__{}", definition.lib_id, &digest[..16]);
        let plain = definition.renamed(&name)?;
        if let Some(existing) = self.definitions.get(&name)
            && existing != &plain
        {
            bail!("conflicting Zener symbol definitions for generated library entry '{name}'");
        }
        self.definitions.insert(name.clone(), plain);
        let qualified = definition.renamed(&format!("{NICKNAME}:{name}"))?;
        Ok(format_tree(&qualified.sexpr, FormatMode::Normal))
    }

    /// Include library files in the same atomic-write/rollback set as pages.
    pub(super) fn pending_writes(
        &self, directory: &Path, document: &SchDocument,
    ) -> Result<Vec<PendingWrite>> {
        let prefix = format!("{NICKNAME}:");
        let mut definitions = self.definitions.clone();
        // Native power symbols are intentionally retained by reconciliation.
        // Keep previously generated definitions that still have a placed user,
        // even when their originating net no longer requests that symbol.
        let library_source = read_project_file(directory, FILE)?;
        let previous = library_source.as_deref().map(pcb_sexpr::parse).transpose()?;
        if let Some(previous) = &previous
            && (previous.as_list().and_then(|items| items.first()).and_then(Sexpr::as_sym)
                != Some("kicad_symbol_lib")
                || field(previous, "generator") != Some(GENERATOR))
        {
            bail!("refusing to overwrite unrelated {FILE}");
        }
        for page in &document.pages {
            for item in &page.items {
                let SchItem::Symbol(symbol) = item else { continue };
                let Some(name) = symbol.lib_id.strip_prefix(&prefix) else { continue };
                if definitions.contains_key(name) {
                    continue;
                }
                let prior = previous.as_ref().and_then(|root| {
                    root.find_all_lists("symbol").into_iter()
                        .find(|items| items.get(1).and_then(Sexpr::as_atom) == Some(name))
                });
                let definition = if let Some(items) = prior {
                    SymbolDefinition::from_kicad_symbol_sexpr(&format_tree(
                        &Sexpr::list(items.to_vec()), FormatMode::Normal,
                    ))?
                } else {
                    page.library.definitions.get(symbol.library_key())
                        .context("missing cached generated symbol")?.renamed(name)?
                };
                definitions.insert(name.to_owned(), definition);
            }
        }
        if definitions.is_empty() && previous.is_none() {
            return Ok(Vec::new());
        }

        let mut library = vec![
            Sexpr::symbol("kicad_symbol_lib"),
            pcb_sexpr::parse("(version 20251024)")?,
            Sexpr::list(vec![Sexpr::symbol("generator"), Sexpr::string(GENERATOR)]),
        ];
        library.extend(definitions.values().map(|definition| (*definition.sexpr).clone()));
        let library = format_tree(&Sexpr::list(library), FormatMode::Normal);

        let table_source = read_project_file(directory, "sym-lib-table")?;
        let mut table = pcb_sexpr::parse(
            table_source.as_deref().unwrap_or("(sym_lib_table (version 7))"),
        )?;
        if table.as_list().and_then(|items| items.first()).and_then(Sexpr::as_sym)
            != Some("sym_lib_table")
        {
            bail!("invalid sym-lib-table");
        }
        let matching = table.find_all_lists("lib").into_iter().filter(|items| {
            entry_field(items, "name") == Some(NICKNAME)
        }).collect::<Vec<_>>();
        let mut writes = Vec::new();
        if matching.is_empty() {
            let entry = format!(
                r#"(lib (name "{NICKNAME}") (type "KiCad") (uri "{URI}") (options "") (descr ""))"#,
            );
            table.as_list_mut().context("invalid sym-lib-table")?.push(pcb_sexpr::parse(&entry)?);
            writes.push(PendingWrite {
                path: project_schematic_path(directory, "sym-lib-table")?,
                source: table_source,
                next: Some(format!("{}\n", format_tree(&table, FormatMode::Normal))),
            });
        } else if matching.len() != 1
            || entry_field(matching[0], "uri") != Some(URI)
            || entry_field(matching[0], "type") != Some("KiCad")
        {
            bail!("symbol library nickname '{NICKNAME}' is already in use");
        }
        let next = format!("{library}\n");
        if library_source.as_deref() != Some(next.as_str()) {
            // Publish the library before its table entry.
            writes.insert(0, PendingWrite {
                path: project_schematic_path(directory, FILE)?,
                source: library_source,
                next: Some(next),
            });
        }
        Ok(writes)
    }
}

fn field<'a>(node: &'a Sexpr, name: &str) -> Option<&'a str> {
    node.find_list(name)?.get(1)?.as_atom()
}

fn entry_field<'a>(entry: &'a [Sexpr], name: &str) -> Option<&'a str> {
    pcb_sexpr::find_child_list(entry, name)?.get(1)?.as_atom()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_distinguish_sources_and_remain_stable_for_component_updates() {
        let a = r#"(symbol "Part" (symbol "Part_1_1"))"#;
        let b = r#"(symbol "Part" (symbol "Part_1_1" (pin passive line (at 0 0 0)
            (length 0) (name "P") (number "1"))))"#;
        let first = "package://example/a.kicad_sym";
        let second = "package://example/b.kicad_sym";
        let mut lib = SymbolLibrary::default();
        let first_raw = lib.qualify(a, Some(first)).unwrap();
        let second_raw = lib.qualify(a, Some(second)).unwrap();
        let id = |raw: &str| SymbolDefinition::from_kicad_symbol_sexpr(raw).unwrap().lib_id;
        assert_ne!(id(&first_raw), id(&second_raw));
        assert!(lib.qualify(b, Some(first)).is_err());

        let mut updated = SymbolLibrary::default();
        assert_eq!(id(&updated.qualify(b, Some(first)).unwrap()), id(&first_raw));
        assert_eq!(lib.qualify(a, Some(first)).unwrap(), first_raw);
    }

    #[test]
    fn refuses_to_replace_unrelated_generated_library_or_nickname() {
        let dir = tempfile::tempdir().unwrap();
        let mut lib = SymbolLibrary::default();
        lib.qualify(r#"(symbol "Part" (symbol "Part_1_1"))"#, None).unwrap();
        let file = dir.path().join(FILE);
        let table = dir.path().join("sym-lib-table");
        std::fs::write(&file, "(kicad_symbol_lib (generator user))").unwrap();
        assert!(lib.pending_writes(dir.path(), &SchDocument::default()).is_err());
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&table, r#"(sym_lib_table (version 7)
          (lib (name "ZenerGenerated") (type "KiCad") (uri "user.kicad_sym")))"#).unwrap();
        assert!(lib.pending_writes(dir.path(), &SchDocument::default()).is_err());
        assert!(!file.exists());
        assert!(std::fs::read_to_string(table).unwrap().contains("user.kicad_sym"));
    }
}
