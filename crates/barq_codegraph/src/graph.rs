use crate::error::CodeGraphError;
use crate::merkle::{MerkleDiff, diff_merkle, scan_workspace_merkle};
use crate::parser::{ParsedFile, SymbolChunk, parse_source_file};
use crate::search::{
    CompressionLevel, HybridHit, SearchCandidate, decode_embedding, encode_embedding,
    fuse_and_compress,
};
use serde::{Deserialize, Serialize};
use sqlez::connection::Connection;
use sqlez::statement::Statement;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolRecord {
    pub id: String,
    pub file_path: String,
    pub name: String,
    pub kind: String,
    pub signature: String,
    pub start_line: u32,
    pub end_line: u32,
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImpactReport {
    pub symbol: String,
    pub affected_symbols: Vec<String>,
    pub affected_files: Vec<String>,
    pub affected_tests: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EditPreview {
    pub file_path: String,
    pub has_syntax_error: bool,
    pub added_symbols: Vec<String>,
    pub removed_symbols: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexStats {
    pub files_indexed: usize,
    pub files_removed: usize,
    pub merkle_root: String,
}

pub struct CodeGraph {
    conn: Connection,
}

impl CodeGraph {
    pub fn open_in_memory() -> Result<Self, CodeGraphError> {
        let conn = Connection::open_memory(None);
        let graph = Self { conn };
        graph.init_schema()?;
        Ok(graph)
    }

    pub fn open_file(path: &Path) -> Result<Self, CodeGraphError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let uri = path.to_string_lossy().to_string();
        let conn = Connection::open_file(&uri);
        let graph = Self { conn };
        graph.init_schema()?;
        Ok(graph)
    }

    fn init_schema(&self) -> Result<(), CodeGraphError> {
        for ddl in [
            "CREATE TABLE IF NOT EXISTS files (
                path TEXT PRIMARY KEY,
                sha256 TEXT NOT NULL,
                has_error INTEGER NOT NULL DEFAULT 0
            );",
            "CREATE TABLE IF NOT EXISTS symbols (
                id TEXT PRIMARY KEY,
                file_path TEXT NOT NULL,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                signature TEXT NOT NULL,
                body TEXT NOT NULL,
                start_line INTEGER NOT NULL,
                end_line INTEGER NOT NULL,
                is_test INTEGER NOT NULL DEFAULT 0,
                embedding BLOB NOT NULL
            );",
            "CREATE INDEX IF NOT EXISTS idx_symbols_name ON symbols(name);",
            "CREATE INDEX IF NOT EXISTS idx_symbols_file ON symbols(file_path);",
            "CREATE TABLE IF NOT EXISTS edges (
                caller_id TEXT NOT NULL,
                caller_name TEXT NOT NULL,
                callee_name TEXT NOT NULL,
                PRIMARY KEY (caller_id, callee_name)
            );",
            "CREATE INDEX IF NOT EXISTS idx_edges_callee ON edges(callee_name);",
            "CREATE TABLE IF NOT EXISTS test_coverage (
                symbol_name TEXT NOT NULL,
                test_file TEXT NOT NULL,
                PRIMARY KEY (symbol_name, test_file)
            );",
            "CREATE VIRTUAL TABLE IF NOT EXISTS symbols_fts USING fts5(
                symbol_id UNINDEXED,
                name,
                signature,
                body
            );",
        ] {
            self.conn.exec(ddl)?()?;
        }
        Ok(())
    }

    pub fn index_directory(&self, root: &Path) -> Result<IndexStats, CodeGraphError> {
        let previous = self.load_indexed_hashes()?;
        let snapshot = scan_workspace_merkle(root)?;
        let diff: MerkleDiff = diff_merkle(&previous, &snapshot);

        self.conn.exec("BEGIN IMMEDIATE")?()?;
        let update_result = (|| -> Result<IndexStats, CodeGraphError> {
            for deleted_path in &diff.deleted {
                self.remove_file_records(deleted_path)?;
            }

            let mut files_indexed = 0usize;
            for path in diff.added.iter().chain(diff.modified.iter()) {
                let full_path = root.join(path);
                let source = fs::read_to_string(&full_path)?;
                let parsed = parse_source_file(path, &source)?;
                let sha256 = snapshot.files.get(path).cloned().unwrap_or_default();
                self.upsert_parsed_file(&parsed, &sha256)?;
                files_indexed += 1;
            }

            Ok(IndexStats {
                files_indexed,
                files_removed: diff.deleted.len(),
                merkle_root: diff.root_hash.clone(),
            })
        })();

        match update_result {
            Ok(stats) => {
                self.conn.exec("COMMIT")?()?;
                Ok(stats)
            }
            Err(err) => {
                let _rollback = self.conn.exec("ROLLBACK").and_then(|mut exec| exec());
                Err(err)
            }
        }
    }

    fn load_indexed_hashes(&self) -> Result<BTreeMap<String, String>, CodeGraphError> {
        let rows: Vec<(String, String)> =
            self.conn
                .select::<(String, String)>("SELECT path, sha256 FROM files")?()?;
        Ok(rows.into_iter().collect())
    }

    fn remove_file_records(&self, file_path: &str) -> Result<(), CodeGraphError> {
        self.conn.exec_bound::<&str>(
            "DELETE FROM symbols_fts WHERE symbol_id IN (SELECT id FROM symbols WHERE file_path = ?)",
        )?(file_path)?;
        self.conn.exec_bound::<&str>(
            "DELETE FROM edges WHERE caller_id IN (SELECT id FROM symbols WHERE file_path = ?)",
        )?(file_path)?;
        self.conn
            .exec_bound::<&str>("DELETE FROM symbols WHERE file_path = ?")?(file_path)?;
        self.conn
            .exec_bound::<&str>("DELETE FROM files WHERE path = ?")?(file_path)?;
        Ok(())
    }

    fn upsert_parsed_file(&self, parsed: &ParsedFile, sha256: &str) -> Result<(), CodeGraphError> {
        self.remove_file_records(&parsed.file_path)?;

        self.conn.exec_bound::<(&str, &str, i32)>(
            "INSERT INTO files (path, sha256, has_error) VALUES (?, ?, ?)",
        )?((
            parsed.file_path.as_str(),
            sha256,
            i32::from(parsed.has_error),
        ))?;

        let mut insert_symbol = Statement::prepare(
            &self.conn,
            "INSERT INTO symbols (id, file_path, name, kind, signature, body, start_line, end_line, is_test, embedding)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )?;
        let mut insert_fts = Statement::prepare(
            &self.conn,
            "INSERT INTO symbols_fts (symbol_id, name, signature, body) VALUES (?, ?, ?, ?)",
        )?;
        let mut insert_edge = Statement::prepare(
            &self.conn,
            "INSERT OR IGNORE INTO edges (caller_id, caller_name, callee_name) VALUES (?, ?, ?)",
        )?;

        for symbol in &parsed.symbols {
            let embed_input = format!("{} {} {}", symbol.name, symbol.signature, symbol.body);
            let embedding_blob = encode_embedding(&embed_input);
            insert_symbol
                .with_bindings(&(
                    symbol.id.as_str(),
                    symbol.file_path.as_str(),
                    symbol.name.as_str(),
                    symbol.kind.as_str(),
                    symbol.signature.as_str(),
                    symbol.body.as_str(),
                    symbol.start_line as i32,
                    symbol.end_line as i32,
                    i32::from(symbol.is_test),
                    embedding_blob.as_slice(),
                ))?
                .exec()?;

            insert_fts
                .with_bindings(&(
                    symbol.id.as_str(),
                    symbol.name.as_str(),
                    symbol.signature.as_str(),
                    symbol.body.as_str(),
                ))?
                .exec()?;

            for callee in &symbol.calls {
                insert_edge
                    .with_bindings(&(symbol.id.as_str(), symbol.name.as_str(), callee.as_str()))?
                    .exec()?;
            }
        }
        Ok(())
    }

    /// Anti-hallucination symbol existence check (`forge atlas has <symbol>`).
    pub fn atlas_has(&self, symbol_name: &str) -> Result<bool, CodeGraphError> {
        let count: Option<i64> = self
            .conn
            .select_row_bound::<&str, i64>("SELECT 1 FROM symbols WHERE name = ? LIMIT 1")?(
            symbol_name,
        )?;
        Ok(count.is_some())
    }

    pub fn find_callers(&self, symbol_name: &str) -> Result<Vec<SymbolRecord>, CodeGraphError> {
        let rows: Vec<(String, String, String, String, String, i32, i32, i32)> = self
            .conn
            .select_bound::<&str, (String, String, String, String, String, i32, i32, i32)>(
                "SELECT DISTINCT s.id, s.file_path, s.name, s.kind, s.signature, s.start_line, s.end_line, s.is_test
                 FROM edges e
                 JOIN symbols s ON s.id = e.caller_id
                 WHERE e.callee_name = ?
                 ORDER BY s.file_path, s.start_line",
            )?(symbol_name)?;

        Ok(rows
            .into_iter()
            .map(
                |(id, file_path, name, kind, signature, start_line, end_line, is_test)| {
                    SymbolRecord {
                        id,
                        file_path,
                        name,
                        kind,
                        signature,
                        start_line: start_line as u32,
                        end_line: end_line as u32,
                        is_test: is_test != 0,
                    }
                },
            )
            .collect())
    }

    pub fn record_test_coverage(
        &self,
        symbol_name: &str,
        test_file: &str,
    ) -> Result<(), CodeGraphError> {
        self.conn.exec_bound::<(&str, &str)>(
            "INSERT OR IGNORE INTO test_coverage (symbol_name, test_file) VALUES (?, ?)",
        )?((symbol_name, test_file))?;
        Ok(())
    }

    /// Transitive blast radius via SQLite recursive CTE with explicit cycle detection.
    pub fn get_change_impact(
        &self,
        symbol_name: &str,
        max_depth: u32,
    ) -> Result<ImpactReport, CodeGraphError> {
        let rows: Vec<(String, String, i32)> = self
            .conn
            .select_bound::<(&str, i32), (String, String, i32)>(
                "WITH RECURSIVE impact_chain(sym, visited, depth) AS (
                    SELECT ?1, ',' || ?1 || ',', 0
                    UNION ALL
                    SELECT e.caller_name,
                           ic.visited || e.caller_name || ',',
                           ic.depth + 1
                    FROM edges e
                    JOIN impact_chain ic ON e.callee_name = ic.sym
                    WHERE ic.depth < ?2
                      AND instr(ic.visited, ',' || e.caller_name || ',') = 0
                )
                SELECT DISTINCT ic.sym, COALESCE(s.file_path, ''), COALESCE(s.is_test, 0)
                FROM impact_chain ic
                LEFT JOIN symbols s ON s.name = ic.sym
                ORDER BY s.file_path, ic.sym",
            )?((symbol_name, max_depth as i32))?;

        let mut affected_symbols = BTreeSet::new();
        let mut affected_files = BTreeSet::new();
        let mut affected_tests = BTreeSet::new();

        for (sym, file_path, is_test) in rows {
            affected_symbols.insert(sym.clone());
            if !file_path.is_empty() {
                affected_files.insert(file_path.clone());
                if is_test != 0 {
                    affected_tests.insert(file_path);
                }
            }
            let recorded: Vec<String> = self.conn.select_bound::<&str, String>(
                "SELECT test_file FROM test_coverage WHERE symbol_name = ?",
            )?(&sym)?;
            for test_file in recorded {
                affected_tests.insert(test_file);
            }
        }

        Ok(ImpactReport {
            symbol: symbol_name.to_string(),
            affected_symbols: affected_symbols.into_iter().collect(),
            affected_files: affected_files.into_iter().collect(),
            affected_tests: affected_tests.into_iter().collect(),
        })
    }

    pub fn preview_edit(
        &self,
        relative_path: &str,
        proposed_source: &str,
    ) -> Result<EditPreview, CodeGraphError> {
        let parsed = parse_source_file(relative_path, proposed_source)?;
        let existing_names: BTreeSet<String> = self
            .conn
            .select_bound::<&str, String>("SELECT name FROM symbols WHERE file_path = ?")?(
            relative_path,
        )?
        .into_iter()
        .collect();

        let proposed_names: BTreeSet<String> =
            parsed.symbols.iter().map(|sym| sym.name.clone()).collect();

        let added_symbols = proposed_names
            .difference(&existing_names)
            .cloned()
            .collect();
        let removed_symbols = existing_names
            .difference(&proposed_names)
            .cloned()
            .collect();

        Ok(EditPreview {
            file_path: relative_path.to_string(),
            has_syntax_error: parsed.has_error,
            added_symbols,
            removed_symbols,
        })
    }

    pub fn hybrid_search(
        &self,
        query: &str,
        limit: usize,
        token_budget: usize,
        preferred_level: CompressionLevel,
    ) -> Result<Vec<HybridHit>, CodeGraphError> {
        let fts_query = sanitize_fts_query(query);
        let mut bm25_ranks: BTreeMap<String, usize> = BTreeMap::new();
        if !fts_query.is_empty() {
            let fts_rows: Vec<String> = self.conn.select_bound::<(&str, i32), String>(
                "SELECT symbol_id FROM symbols_fts WHERE symbols_fts MATCH ? ORDER BY bm25(symbols_fts) LIMIT ?",
            )?((fts_query.as_str(), (limit * 4).max(20) as i32))?;
            for (rank, symbol_id) in fts_rows.into_iter().enumerate() {
                bm25_ranks.insert(symbol_id, rank + 1);
            }
        }

        let all_rows: Vec<(String, String, String, String, String, Vec<u8>)> = self
            .conn
            .select::<(String, String, String, String, String, Vec<u8>)>(
                "SELECT id, file_path, name, signature, body, embedding FROM symbols",
            )?()?;

        let mut candidates = Vec::with_capacity(all_rows.len());
        for (id, file_path, name, signature, body, blob) in all_rows {
            let vector = decode_embedding(&blob);
            candidates.push(SearchCandidate {
                id,
                file_path,
                name,
                signature,
                body,
                embedding: vector,
            });
        }

        Ok(fuse_and_compress(
            query,
            &bm25_ranks,
            &candidates,
            limit,
            token_budget,
            preferred_level,
        ))
    }

    pub fn symbol_count(&self) -> Result<usize, CodeGraphError> {
        let count: Option<i64> = self
            .conn
            .select_row::<i64>("SELECT COUNT(*) FROM symbols")?()?;
        Ok(count.unwrap_or(0) as usize)
    }

    pub fn symbol_chunks_for_file(
        &self,
        file_path: &str,
    ) -> Result<Vec<SymbolChunk>, CodeGraphError> {
        let rows: Vec<(
            String,
            String,
            String,
            String,
            String,
            String,
            i32,
            i32,
            i32,
        )> = self.conn.select_bound::<&str, (
            String,
            String,
            String,
            String,
            String,
            String,
            i32,
            i32,
            i32,
        )>(
            "SELECT id, file_path, name, kind, signature, body, start_line, end_line, is_test
                 FROM symbols WHERE file_path = ? ORDER BY start_line",
        )?(file_path)?;

        Ok(rows
            .into_iter()
            .map(
                |(id, file_path, name, kind, signature, body, start_line, end_line, is_test)| {
                    SymbolChunk {
                        id,
                        file_path,
                        name,
                        kind,
                        signature,
                        body,
                        start_line: start_line as u32,
                        end_line: end_line as u32,
                        is_test: is_test != 0,
                        calls: Vec::new(),
                    }
                },
            )
            .collect())
    }
}

fn sanitize_fts_query(query: &str) -> String {
    let tokens: Vec<String> = query
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .map(str::trim)
        .filter(|token| token.len() >= 2)
        .map(|token| format!("\"{token}\""))
        .collect();
    tokens.join(" OR ")
}
