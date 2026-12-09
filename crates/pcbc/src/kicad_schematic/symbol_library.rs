//! Project-local library of evaluated Zener symbols. A materialized library
//! also works for split/inherited definitions and needs no dependency cache
//! paths in the persisted KiCad project.
use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, bail};
use pcb_kicad_sch::{
    SchDocument, SchItem, SymbolDefinition,
    identity::{GENERATED_SYMBOL_LIBRARY_NICKNAME as NICKNAME, generated_symbol_lib_id},
};
use pcb_sexpr::{
    Sexpr,
    formatter::{FormatMode, format_tree},
};

use super::{PendingWrite, project_schematic_path, read_project_file};

const FILE: &str = "zener-generated.kicad_sym";
const URI: &str = "${KIPRJMOD}/zener-generated.kicad_sym";
const GENERATOR: &str = "zener_generated_symbol_library";
const TABLE: &str = "sym-lib-table";

#[derive(Default)]
pub(super) struct SymbolLibrary {
    definitions: BTreeMap<String, SymbolDefinition>,
}

impl SymbolLibrary {
    /// Assign a project-local identity to an evaluated bare symbol.
    pub(super) fn qualify(
        &mut self,
        definition: &SymbolDefinition,
        source: Option<&str>,
    ) -> Result<SymbolDefinition> {
        let id = generated_symbol_lib_id(definition, source);
        let name = generated_symbol_name(&id).context("invalid generated symbol ID")?;
        let plain = definition.renamed(name)?;
        if let Some(existing) = self.definitions.get(name)
            && existing != &plain
        {
            bail!("conflicting Zener symbol definitions for generated library entry '{name}'");
        }
        self.definitions.insert(name.to_owned(), plain);
        definition.renamed(&id)
    }

    /// Include library files in the same atomic-write/rollback set as pages.
    pub(super) fn pending_writes(
        &self,
        directory: &Path,
        document: &SchDocument,
    ) -> Result<Vec<PendingWrite>> {
        let placed = document
            .pages
            .iter()
            .flat_map(|page| {
                page.items.iter().filter_map(move |item| {
                    let SchItem::Symbol(symbol) = item else {
                        return None;
                    };
                    Some((page, symbol, nickname_symbol_name(&symbol.lib_id)?))
                })
            })
            .collect::<Vec<_>>();
        let generating = placed
            .iter()
            .any(|(_, _, name)| self.definitions.contains_key(*name));
        let possible_history = placed.iter().any(|(_, _, name)| has_generated_suffix(name));
        if !generating && !possible_history && !placed.is_empty() {
            return Ok(Vec::new());
        }

        let library_source = match read_project_file(directory, FILE) {
            Ok(source) => source,
            Err(_) if !generating => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let previous = library_source
            .as_deref()
            .and_then(|source| pcb_sexpr::parse(source).ok())
            .filter(library_owned);
        let previous_entries = previous
            .as_ref()
            .into_iter()
            .flat_map(|library| {
                library
                    .find_all_lists("symbol")
                    .into_iter()
                    .filter_map(|entry| {
                        let name = entry.get(1)?.as_atom()?;
                        has_generated_suffix(name).then_some((name, entry))
                    })
            })
            .collect::<BTreeMap<_, _>>();
        let managed = generating
            || placed
                .iter()
                .any(|(_, _, name)| previous_entries.contains_key(*name));
        if !managed && !possible_history && previous.is_none() {
            return Ok(Vec::new());
        }
        if generating && library_source.is_some() && previous.is_none() {
            bail!("refusing to overwrite unrelated or malformed {FILE}");
        }

        let table_source = match read_project_file(directory, TABLE) {
            Ok(source) => source,
            Err(_) if !managed => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let source = table_source
            .as_deref()
            .unwrap_or("(sym_lib_table (version 7)\n)\n");
        let table = match pcb_sexpr::parse(source) {
            Ok(table) if root_tag(&table) == Some("sym_lib_table") => table,
            _ if !managed => return Ok(Vec::new()),
            _ => bail!("invalid sym-lib-table"),
        };
        let matching = table
            .find_all_lists("lib")
            .into_iter()
            .filter(|items| {
                pcb_sexpr::find_all_child_lists(items, "name")
                    .iter()
                    .any(|name| name.get(1).and_then(Sexpr::as_atom) == Some(NICKNAME))
            })
            .collect::<Vec<_>>();
        let owns_registration = matches!(matching.as_slice(), [entry]
            if entry_field(entry, "name") == Some(NICKNAME)
                && entry_field(entry, "uri") == Some(URI)
                && entry_field(entry, "type") == Some("KiCad"));
        // A marked library identifies historical entries. If the file itself
        // was deleted, its existing table registration and a generated name
        // together identify entries we can reconstruct from the page caches.
        let recover = owns_registration && library_source.is_none() && possible_history;
        let prune = owns_registration && previous.is_some() && placed.is_empty();
        if !managed && !recover && !prune {
            return Ok(Vec::new());
        }
        if !matching.is_empty() && !owns_registration {
            bail!("symbol library nickname '{NICKNAME}' is already in use");
        }
        if let [entry] = matching.as_slice()
            && pcb_sexpr::find_child_list(entry, "disabled").is_some()
        {
            bail!("project symbol library nickname '{NICKNAME}' is disabled");
        }

        let mut definitions = BTreeMap::new();
        for (page, symbol, name) in placed {
            if definitions.contains_key(name) {
                continue;
            }
            let definition = if let Some(definition) = self.definitions.get(name) {
                definition.clone()
            } else if let Some(items) = previous_entries.get(name) {
                SymbolDefinition::from_kicad_symbol_sexpr(&format_tree(
                    &Sexpr::list(items.to_vec()),
                    FormatMode::Normal,
                ))?
            } else if recover && has_generated_suffix(name) {
                page.library
                    .definitions
                    .get(symbol.library_key())
                    .context("missing cached generated symbol")?
                    .renamed(name)?
            } else {
                bail!(
                    "symbol library nickname '{NICKNAME}' is also used by external symbol '{name}'"
                );
            };
            definitions.insert(name, definition);
        }
        let mut library = vec![
            Sexpr::symbol("kicad_symbol_lib"),
            pcb_sexpr::parse("(version 20251024)")?,
            Sexpr::list(vec![Sexpr::symbol("generator"), Sexpr::string(GENERATOR)]),
        ];
        library.extend(
            definitions
                .values()
                .map(|definition| (*definition.sexpr).clone()),
        );
        let library = format_tree(&Sexpr::list(library), FormatMode::Normal);

        let mut writes = Vec::new();
        if matching.is_empty() {
            let entry = format!(
                r#"(lib (name "{NICKNAME}") (type "KiCad") (uri "{URI}") (options "") (descr ""))"#,
            );
            let closing = table.span.end - 1;
            let next = format!("{}\n  {entry}\n{}", &source[..closing], &source[closing..]);
            writes.push(PendingWrite {
                path: project_schematic_path(directory, TABLE)?,
                source: table_source,
                next: Some(next),
            });
        }
        let next = format!("{library}\n");
        if library_source.as_deref() != Some(next.as_str()) {
            // Publish the library before its table entry.
            writes.insert(
                0,
                PendingWrite {
                    path: project_schematic_path(directory, FILE)?,
                    source: library_source,
                    next: Some(next),
                },
            );
        }
        Ok(writes)
    }
}

fn nickname_symbol_name(lib_id: &str) -> Option<&str> {
    lib_id.strip_prefix(NICKNAME)?.strip_prefix(':')
}

fn generated_symbol_name(lib_id: &str) -> Option<&str> {
    let name = nickname_symbol_name(lib_id)?;
    has_generated_suffix(name).then_some(name)
}

fn has_generated_suffix(name: &str) -> bool {
    name.rsplit_once("__").is_some_and(|(stem, suffix)| {
        !stem.is_empty()
            && suffix.len() == 16
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn root_tag(node: &Sexpr) -> Option<&str> {
    node.as_list()?.first()?.as_sym()
}

fn library_owned(node: &Sexpr) -> bool {
    let Some(items) = node.as_list() else {
        return false;
    };
    root_tag(node) == Some("kicad_symbol_lib") && entry_field(items, "generator") == Some(GENERATOR)
}

fn entry_field<'a>(entry: &'a [Sexpr], name: &str) -> Option<&'a str> {
    let matches = pcb_sexpr::find_all_child_lists(entry, name);
    let [field] = matches.as_slice() else {
        return None;
    };
    let [_, value] = *field else { return None };
    value.as_atom()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_distinguish_sources_and_remain_stable_for_component_updates() {
        let a = SymbolDefinition::from_kicad_symbol_sexpr(r#"(symbol "Part" (symbol "Part_1_1"))"#)
            .unwrap();
        let b = SymbolDefinition::from_kicad_symbol_sexpr(
            r#"(symbol "Part" (symbol "Part_1_1" (pin passive line (at 0 0 0)
            (length 0) (name "P") (number "1"))))"#,
        )
        .unwrap();
        let first = "package://example/a.kicad_sym";
        let second = "package://example/b.kicad_sym";
        let mut lib = SymbolLibrary::default();
        let first_definition = lib.qualify(&a, Some(first)).unwrap();
        let second_definition = lib.qualify(&a, Some(second)).unwrap();
        assert_ne!(first_definition.lib_id, second_definition.lib_id);
        assert!(lib.qualify(&b, Some(first)).is_err());

        let mut updated = SymbolLibrary::default();
        assert_eq!(
            updated.qualify(&b, Some(first)).unwrap().lib_id,
            first_definition.lib_id
        );
        assert_eq!(lib.qualify(&a, Some(first)).unwrap(), first_definition);
        assert_ne!(
            updated.qualify(&a, None).unwrap().lib_id,
            updated.qualify(&b, None).unwrap().lib_id
        );
    }

    #[test]
    fn prunes_the_final_definition_when_an_owned_library_has_no_placements() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let table = dir.path().join(TABLE);
        std::fs::write(
            &file,
            format!(
                r#"(kicad_symbol_lib (version 20251024) (generator "{GENERATOR}")
                (symbol "Part__0123456789abcdef" (symbol "Part__0123456789abcdef_1_1")))"#
            ),
        )
        .unwrap();
        let table_source = format!(
            r#"(sym_lib_table (version 7)
            (lib (name "{NICKNAME}") (type "KiCad") (uri "{URI}")))"#
        );
        std::fs::write(table, &table_source).unwrap();

        let library = SymbolLibrary::default();
        let document = SchDocument::default();
        let mut writes = library.pending_writes(dir.path(), &document).unwrap();
        assert_eq!(writes.len(), 1);
        let write = writes.pop().unwrap();
        assert_eq!(write.path.file_name().unwrap(), FILE);
        let next = write.next.unwrap();
        let syntax = pcb_sexpr::parse(&next).unwrap();
        assert!(library_owned(&syntax));
        assert!(syntax.find_all_lists("symbol").is_empty());
        std::fs::write(file, next).unwrap();
        assert!(
            library
                .pending_writes(dir.path(), &document)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn refuses_to_replace_unrelated_library_or_unusable_registration() {
        let dir = tempfile::tempdir().unwrap();
        let mut lib = SymbolLibrary::default();
        let part =
            SymbolDefinition::from_kicad_symbol_sexpr(r#"(symbol "Part" (symbol "Part_1_1"))"#)
                .unwrap();
        let id = lib.qualify(&part, None).unwrap().lib_id;
        let document = SchDocument::from_kicad_sch(&format!(
            r#"(kicad_sch (version 20260306) (uuid "root")
                (symbol (lib_id "{id}") (at 0 0 0) (unit 1) (uuid "placed")))"#
        ))
        .unwrap();
        let file = dir.path().join(FILE);
        let table = dir.path().join(TABLE);
        std::fs::write(&file, "(kicad_symbol_lib (generator user))").unwrap();
        assert!(lib.pending_writes(dir.path(), &document).is_err());
        assert!(
            lib.pending_writes(dir.path(), &SchDocument::default())
                .unwrap()
                .is_empty()
        );
        std::fs::remove_file(&file).unwrap();

        let entry = format!(r#"(lib (name "{NICKNAME}") (type "KiCad") (uri "{URI}"))"#);
        let disabled =
            format!(r#"(lib (name "{NICKNAME}") (type "KiCad") (uri "{URI}") (disabled))"#);
        let conflict =
            format!(r#"(lib (name "{NICKNAME}") (type "KiCad") (uri "user.kicad_sym"))"#);
        for (source, message) in [
            (
                format!("(sym_lib_table (version 7) {conflict})"),
                "already in use",
            ),
            (
                format!("(sym_lib_table (version 7) {disabled})"),
                "disabled",
            ),
            (
                format!("(sym_lib_table (version 7) {entry} {entry})"),
                "already in use",
            ),
            ("(sym_lib_table".to_owned(), "invalid sym-lib-table"),
        ] {
            std::fs::write(&table, &source).unwrap();
            let error = lib.pending_writes(dir.path(), &document).err().unwrap();
            assert!(error.to_string().contains(message), "{error:#}");
            assert!(!file.exists());
            assert_eq!(std::fs::read_to_string(&table).unwrap(), source);
        }
    }
}
