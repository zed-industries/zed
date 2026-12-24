use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use collections::{HashMap, HashSet, IndexMap};
use futures::FutureExt as _;
use futures::future::{Shared, join_all};
use gpui::{AppContext as _, AsyncApp, Context, Entity, Task};
use itertools::Itertools;
use language::{Buffer, BufferSnapshot, OutlineItem};
use lsp::LanguageServerId;
use rpc::{TypedEnvelope, proto};
use settings::Settings as _;
use text::{Anchor, AnchorRangeExt as _, Bias, PointUtf16};
use util::ResultExt;

use crate::DocumentSymbol;
use crate::lsp_command::{GetDocumentSymbols, LspCommand as _};
use crate::lsp_store::{
    LspStore, LspStoreEvent, RunningFetch, missing_servers_to_query, next_lsp_fetch_id,
    upstream_lsp_query_server_filter,
};
use crate::project_settings::ProjectSettings;

pub(super) type DocumentSymbolsTask =
    Shared<Task<std::result::Result<Vec<OutlineItem<Anchor>>, Arc<anyhow::Error>>>>;

#[derive(Debug, Default)]
pub(super) struct DocumentSymbolsData {
    symbols: HashMap<LanguageServerId, Vec<OutlineItem<Anchor>>>,
    fetched_servers: HashSet<LanguageServerId>,
    symbols_update: Option<RunningFetch<DocumentSymbolsTask>>,
}

impl DocumentSymbolsData {
    pub(super) fn remove_server_data(&mut self, for_server: LanguageServerId) {
        self.symbols.remove(&for_server);
        self.fetched_servers.remove(&for_server);
        RunningFetch::discard_if_queried(&mut self.symbols_update, for_server);
    }

    fn evict(&mut self, for_server: Option<LanguageServerId>) {
        match for_server {
            Some(server_id) => self.remove_server_data(server_id),
            None => {
                self.symbols.clear();
                self.fetched_servers.clear();
                self.symbols_update = None;
            }
        }
    }

    /// Merges the servers' symbol trees, keeping each declaration once per nesting level.
    ///
    /// When servers report different parents for a declaration, the innermost of those parents
    /// keeps it, together with the children from every server.
    fn merged_symbols(&self, snapshot: &BufferSnapshot) -> Vec<OutlineItem<Anchor>> {
        let mut declarations = IndexMap::<_, (&OutlineItem<Anchor>, Option<_>)>::default();
        for (_, items) in self.symbols.iter().sorted_by_key(|(id, _)| **id) {
            let mut ancestors = Vec::<(usize, &Range<Anchor>)>::new();
            for item in items {
                ancestors.truncate(item.depth);
                let reported_parent = ancestors.last().copied();
                let declaration = declarations.entry((
                    item.depth,
                    &item.range,
                    &item.selection_range,
                    &item.text,
                ));
                ancestors.push((declaration.index(), &item.range));
                let (_, parent) = declaration.or_insert((item, reported_parent));
                if let Some((_, range)) = reported_parent
                    && let Some((_, current_range)) = *parent
                    && range.cmp(current_range, snapshot).is_gt()
                {
                    *parent = reported_parent;
                }
            }
        }

        let mut children = HashMap::<_, Vec<_>>::default();
        for (index, (_, parent)) in declarations
            .values()
            .enumerate()
            .sorted_by(|(_, (a, _)), (_, (b, _))| a.range.start.cmp(&b.range.start, snapshot))
        {
            children
                .entry(parent.map(|(parent_index, _)| parent_index))
                .or_default()
                .push(index);
        }

        let mut merged = Vec::with_capacity(declarations.len());
        let mut pending = children.remove(&None).unwrap_or_default();
        pending.reverse();
        while let Some(index) = pending.pop() {
            let (item, _) = declarations[index];
            merged.push(item.clone());
            pending.extend(children.remove(&Some(index)).into_iter().flatten().rev());
        }
        merged
    }
}

impl LspStore {
    pub(super) fn refresh_document_symbols(
        &mut self,
        for_server: Option<LanguageServerId>,
        cx: &mut Context<Self>,
    ) {
        for lsp_data in self.lsp_data.values_mut() {
            if let Some(document_symbols) = &mut lsp_data.document_symbols {
                document_symbols.evict(for_server);
            }
        }

        cx.emit(LspStoreEvent::RefreshDocumentSymbols {
            server_id: for_server,
        });
        if let Some((downstream_client, project_id)) = self.downstream_client.as_ref() {
            downstream_client
                .send(proto::RefreshDocumentSymbols {
                    project_id: *project_id,
                    server_id: for_server.map(|server_id| server_id.to_proto()),
                })
                .context("sending refresh document symbols downstream")
                .log_err();
        }
    }

    pub(super) async fn handle_refresh_document_symbols(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::RefreshDocumentSymbols>,
        mut cx: AsyncApp,
    ) -> anyhow::Result<proto::Ack> {
        lsp_store.update(&mut cx, |lsp_store, cx| {
            let server_id = envelope.payload.server_id.map(LanguageServerId::from_proto);
            lsp_store.refresh_document_symbols(server_id, cx);
        });
        Ok(proto::Ack {})
    }

    /// Returns a task that resolves to the document symbol outline items for
    /// the given buffer.
    ///
    /// Caches results per buffer version so repeated calls for the same version
    /// return immediately. Deduplicates concurrent in-flight requests.
    ///
    /// The returned items contain text and ranges but no syntax highlights.
    /// Callers (e.g. the editor) are responsible for applying highlights
    /// via the buffer's tree-sitter data and the active theme.
    pub fn fetch_document_symbols(
        &mut self,
        buffer: &Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Task<Vec<OutlineItem<Anchor>>> {
        let version_queried_for = buffer.read(cx).version();
        let buffer_id = buffer.read(cx).remote_id();

        let current_servers = self.language_server_ids_for_request(buffer, &GetDocumentSymbols, cx);

        let mut servers_to_query = None;
        if let Some(lsp_data) = self.current_lsp_data(buffer_id) {
            if !version_queried_for.changed_since(&lsp_data.buffer_version)
                && let Some(cached) = &mut lsp_data.document_symbols
            {
                match missing_servers_to_query(
                    &mut cached.symbols,
                    &mut cached.fetched_servers,
                    &current_servers,
                ) {
                    Some(missing_servers) => servers_to_query = Some(missing_servers),
                    None => {
                        let snapshot = buffer.read(cx).snapshot();
                        return Task::ready(cached.merged_symbols(&snapshot));
                    }
                }
            }
            if let Some(document_symbols) = &lsp_data.document_symbols
                && let Some(running) = &document_symbols.symbols_update
                && !version_queried_for.changed_since(&running.version)
                && servers_to_query
                    .as_ref()
                    .is_none_or(|missing| missing.is_subset(&running.servers))
            {
                let running = running.task.clone();
                return cx
                    .background_spawn(async move { running.await.log_err().unwrap_or_default() });
            }
        }

        let doc_symbols_data = self
            .latest_lsp_data(buffer, cx)
            .document_symbols
            .get_or_insert_default();
        let fetch_id = next_lsp_fetch_id();
        let queried_servers = servers_to_query
            .clone()
            .unwrap_or_else(|| current_servers.clone());
        let buffer = buffer.clone();
        let query_version = version_queried_for.clone();
        let new_task = cx
            .spawn({
                let queried_servers = queried_servers.clone();
                async move |lsp_store, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(30))
                        .await;

                    let fetched = lsp_store
                        .update(cx, |lsp_store, cx| {
                            lsp_store.fetch_document_symbols_for_buffer(
                                &buffer,
                                servers_to_query,
                                cx,
                            )
                        })
                        .map_err(Arc::new)?
                        .await
                        .context("fetching document symbols")
                        .map_err(Arc::new);

                    let fetched = match fetched {
                        Ok(fetched) => fetched,
                        Err(e) => {
                            lsp_store
                                .update(cx, |lsp_store, _| {
                                    if let Some(lsp_data) = lsp_store.lsp_data.get_mut(&buffer_id)
                                        && let Some(document_symbols) =
                                            &mut lsp_data.document_symbols
                                    {
                                        RunningFetch::take_finished(
                                            &mut document_symbols.symbols_update,
                                            fetch_id,
                                        );
                                    }
                                })
                                .ok();
                            return Err(e);
                        }
                    };

                    lsp_store
                        .update(cx, |lsp_store, cx| {
                            let snapshot = buffer.read(cx).snapshot();
                            let lsp_data = lsp_store.latest_lsp_data(&buffer, cx);
                            let doc_symbols = lsp_data.document_symbols.get_or_insert_default();

                            if RunningFetch::take_finished(
                                &mut doc_symbols.symbols_update,
                                fetch_id,
                            ) && let Some(fetched_symbols) = fetched
                            {
                                let converted = fetched_symbols
                                    .iter()
                                    .map(|(&server_id, symbols)| {
                                        let mut items = Vec::new();
                                        flatten_document_symbols(symbols, &snapshot, 0, &mut items);
                                        (server_id, items)
                                    })
                                    .collect();
                                if lsp_data.buffer_version == query_version {
                                    doc_symbols.symbols.extend(converted);
                                    doc_symbols.fetched_servers.extend(queried_servers);
                                } else if !lsp_data.buffer_version.changed_since(&query_version) {
                                    lsp_data.buffer_version = query_version;
                                    doc_symbols.symbols = converted;
                                    doc_symbols.fetched_servers = queried_servers;
                                }
                            }
                            doc_symbols.merged_symbols(&snapshot)
                        })
                        .map_err(Arc::new)
                }
            })
            .shared();

        doc_symbols_data.symbols_update = Some(RunningFetch {
            id: fetch_id,
            version: version_queried_for,
            servers: queried_servers,
            task: new_task.clone(),
        });

        cx.background_spawn(async move { new_task.await.log_err().unwrap_or_default() })
    }

    fn fetch_document_symbols_for_buffer(
        &mut self,
        buffer: &Entity<Buffer>,
        for_servers: Option<HashSet<LanguageServerId>>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Option<HashMap<LanguageServerId, Vec<DocumentSymbol>>>>> {
        if let Some((client, project_id)) = self.upstream_client() {
            let request = GetDocumentSymbols;
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(Ok(None));
            }

            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            let request_task = client.request_lsp(
                project_id,
                upstream_lsp_query_server_filter(for_servers.as_ref()),
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(project_id, buffer.read(cx)),
            );
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let Some(lsp_store) = weak_lsp_store.upgrade() else {
                    return Ok(None);
                };
                let Some(responses) = request_task.await? else {
                    return Ok(None);
                };

                let document_symbols = join_all(responses.payload.into_iter().map(|response| {
                    let lsp_store = lsp_store.clone();
                    let buffer = buffer.clone();
                    let cx = cx.clone();
                    async move {
                        (
                            LanguageServerId::from_proto(response.server_id),
                            GetDocumentSymbols
                                .response_from_proto(response.response, lsp_store, buffer, cx)
                                .await,
                        )
                    }
                }))
                .await;

                let mut has_errors = false;
                let result = document_symbols
                    .into_iter()
                    .filter_map(|(server_id, symbols)| match symbols {
                        Ok(symbols) => Some((server_id, symbols)),
                        Err(e) => {
                            has_errors = true;
                            log::error!("Failed to fetch document symbols: {e:#}");
                            None
                        }
                    })
                    .collect::<HashMap<_, _>>();
                anyhow::ensure!(
                    !has_errors || !result.is_empty(),
                    "Failed to fetch document symbols"
                );
                Ok(Some(result))
            })
        } else {
            let symbols_task = self.request_filtered_lsp_locally(
                buffer,
                None::<usize>,
                GetDocumentSymbols,
                for_servers.as_ref(),
                cx,
            );
            cx.background_spawn(async move { Ok(Some(symbols_task.await.into_iter().collect())) })
        }
    }
}

fn flatten_document_symbols(
    symbols: &[DocumentSymbol],
    snapshot: &BufferSnapshot,
    depth: usize,
    output: &mut Vec<OutlineItem<Anchor>>,
) {
    for symbol in symbols {
        let name = super::collapse_newlines(&symbol.name, " ");

        let start = snapshot.clip_point_utf16(symbol.range.start, Bias::Right);
        let end = snapshot.clip_point_utf16(symbol.range.end, Bias::Left);
        let selection_start = snapshot.clip_point_utf16(symbol.selection_range.start, Bias::Right);
        let selection_end = snapshot.clip_point_utf16(symbol.selection_range.end, Bias::Left);

        let range = snapshot.anchor_after(start)..snapshot.anchor_before(end);
        let selection_range =
            snapshot.anchor_after(selection_start)..snapshot.anchor_before(selection_end);

        let (text, name_ranges, source_range_for_text) =
            enriched_symbol_text(&name, start, selection_start, selection_end, snapshot)
                .unwrap_or_else(|| {
                    let name_len = name.len();
                    (name.clone(), vec![0..name_len], selection_range.clone())
                });

        output.push(OutlineItem {
            depth,
            range,
            selection_range,
            source_range_for_text,
            text: text.into(),
            highlight_ranges: Vec::new(),
            name_ranges,
            body_range: None,
            annotation_range: None,
        });

        if !symbol.children.is_empty() {
            flatten_document_symbols(&symbol.children, snapshot, depth + 1, output);
        }
    }
}

/// Tries to build an enriched label by including buffer text from the symbol
/// range start to the selection range end (e.g., "struct Foo" instead of just "Foo").
/// Only uses same-line prefix to avoid pulling in attributes/decorators.
fn enriched_symbol_text(
    name: &str,
    range_start: PointUtf16,
    selection_start: PointUtf16,
    selection_end: PointUtf16,
    snapshot: &BufferSnapshot,
) -> Option<(String, Vec<Range<usize>>, Range<Anchor>)> {
    let text_start = if range_start.row == selection_start.row {
        range_start
    } else {
        PointUtf16::new(selection_start.row, 0)
    };

    let start_offset = snapshot.point_utf16_to_offset(text_start);
    let end_offset = snapshot.point_utf16_to_offset(selection_end);
    if start_offset >= end_offset {
        return None;
    }

    let raw: String = snapshot.text_for_range(start_offset..end_offset).collect();
    let trimmed = raw.trim_start();
    if trimmed.len() <= name.len() || !trimmed.ends_with(name) {
        return None;
    }

    let name_start = trimmed.len() - name.len();
    let leading_ws = raw.len() - trimmed.len();
    let adjusted_start = start_offset + leading_ws;

    Some((
        trimmed.to_string(),
        vec![name_start..trimmed.len()],
        snapshot.anchor_after(adjusted_start)..snapshot.anchor_before(end_offset),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;
    use gpui::TestAppContext;
    use language::lsp_to_symbol_kind;
    use std::sync::atomic::{self, AtomicUsize};
    use text::{OffsetRangeExt, Point, Unclipped};

    fn make_symbol(
        name: &str,
        kind: lsp::SymbolKind,
        range: std::ops::Range<(u32, u32)>,
        selection_range: std::ops::Range<(u32, u32)>,
        children: Vec<DocumentSymbol>,
    ) -> DocumentSymbol {
        use text::PointUtf16;
        DocumentSymbol {
            name: name.to_string(),
            kind: lsp_to_symbol_kind(kind),
            range: Unclipped(PointUtf16::new(range.start.0, range.start.1))
                ..Unclipped(PointUtf16::new(range.end.0, range.end.1)),
            selection_range: Unclipped(PointUtf16::new(
                selection_range.start.0,
                selection_range.start.1,
            ))
                ..Unclipped(PointUtf16::new(
                    selection_range.end.0,
                    selection_range.end.1,
                )),
            children,
        }
    }

    #[gpui::test]
    async fn test_flatten_document_symbols(cx: &mut TestAppContext) {
        let buffer = cx.new(|cx| {
            Buffer::local(
                concat!(
                    "struct Foo {\n",
                    "    bar: u32,\n",
                    "    baz: String,\n",
                    "}\n",
                    "\n",
                    "impl Foo {\n",
                    "    fn new() -> Self {\n",
                    "        Foo { bar: 0, baz: String::new() }\n",
                    "    }\n",
                    "}\n",
                ),
                cx,
            )
        });

        let symbols = vec![
            make_symbol(
                "Foo",
                lsp::SymbolKind::STRUCT,
                (0, 0)..(3, 1),
                (0, 7)..(0, 10),
                vec![
                    make_symbol(
                        "bar",
                        lsp::SymbolKind::FIELD,
                        (1, 4)..(1, 13),
                        (1, 4)..(1, 7),
                        vec![],
                    ),
                    make_symbol(
                        "baz",
                        lsp::SymbolKind::FIELD,
                        (2, 4)..(2, 15),
                        (2, 4)..(2, 7),
                        vec![],
                    ),
                ],
            ),
            make_symbol(
                "Foo",
                lsp::SymbolKind::STRUCT,
                (5, 0)..(9, 1),
                (5, 5)..(5, 8),
                vec![make_symbol(
                    "new",
                    lsp::SymbolKind::FUNCTION,
                    (6, 4)..(8, 5),
                    (6, 7)..(6, 10),
                    vec![],
                )],
            ),
        ];

        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());

        let mut items = Vec::new();
        flatten_document_symbols(&symbols, &snapshot, 0, &mut items);

        assert_eq!(items.len(), 5);

        assert_eq!(items[0].depth, 0);
        assert_eq!(items[0].text, "struct Foo");
        assert_eq!(items[0].name_ranges, vec![7..10]);
        assert_eq!(
            items[0].selection_range.to_point(&snapshot),
            Point::new(0, 7)..Point::new(0, 10)
        );

        assert_eq!(items[1].depth, 1);
        assert_eq!(items[1].text, "bar");
        assert_eq!(items[1].name_ranges, vec![0..3]);
        assert_eq!(
            items[1].selection_range.to_point(&snapshot),
            Point::new(1, 4)..Point::new(1, 7)
        );

        assert_eq!(items[2].depth, 1);
        assert_eq!(items[2].text, "baz");
        assert_eq!(items[2].name_ranges, vec![0..3]);
        assert_eq!(
            items[2].selection_range.to_point(&snapshot),
            Point::new(2, 4)..Point::new(2, 7)
        );

        assert_eq!(items[3].depth, 0);
        assert_eq!(items[3].text, "impl Foo");
        assert_eq!(items[3].name_ranges, vec![5..8]);
        assert_eq!(
            items[3].selection_range.to_point(&snapshot),
            Point::new(5, 5)..Point::new(5, 8)
        );

        assert_eq!(items[4].depth, 1);
        assert_eq!(items[4].text, "fn new");
        assert_eq!(items[4].name_ranges, vec![3..6]);
        assert_eq!(
            items[4].selection_range.to_point(&snapshot),
            Point::new(6, 7)..Point::new(6, 10)
        );
    }

    #[gpui::test]
    async fn test_empty_symbols(cx: &mut TestAppContext) {
        let buffer = cx.new(|cx| Buffer::local("", cx));
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());

        let symbols: Vec<DocumentSymbol> = Vec::new();
        let mut items = Vec::new();
        flatten_document_symbols(&symbols, &snapshot, 0, &mut items);
        assert!(items.is_empty());
    }

    #[gpui::test]
    async fn test_newlines_collapsed_in_name(cx: &mut TestAppContext) {
        let buffer = cx.new(|cx| Buffer::local("x = 1\ny = 2\n", cx));

        let symbols = vec![
            make_symbol(
                "line1\nline2",
                lsp::SymbolKind::VARIABLE,
                (0, 0)..(0, 5),
                (0, 0)..(0, 1),
                vec![],
            ),
            make_symbol(
                "  a  \n  b  ",
                lsp::SymbolKind::VARIABLE,
                (1, 0)..(1, 5),
                (1, 0)..(1, 1),
                vec![],
            ),
            make_symbol(
                "a\r\nb",
                lsp::SymbolKind::VARIABLE,
                (0, 0)..(1, 5),
                (0, 0)..(0, 1),
                vec![],
            ),
            make_symbol(
                "a\n\nb",
                lsp::SymbolKind::VARIABLE,
                (0, 0)..(1, 5),
                (0, 0)..(0, 1),
                vec![],
            ),
        ];

        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let mut items = Vec::new();
        flatten_document_symbols(&symbols, &snapshot, 0, &mut items);

        assert_eq!(items.len(), 4);
        assert_eq!(items[0].text, "line1 line2");
        assert_eq!(items[1].text, "a b");
        assert_eq!(items[2].text, "a b");
        assert_eq!(items[3].text, "a b");
    }

    #[gpui::test]
    async fn test_merged_symbols(cx: &mut TestAppContext) {
        let buffer = cx.new(|cx| Buffer::local("pub struct Foo\n".repeat(12), cx));
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let symbol = |name: &str, start_row, end_row, children| {
            make_symbol(
                name,
                lsp::SymbolKind::MODULE,
                (start_row, 0)..(end_row, 1),
                (start_row, 0)..(start_row, 1),
                children,
            )
        };
        let foo = |name: &str| {
            make_symbol(
                name,
                lsp::SymbolKind::STRUCT,
                (0, 0)..(3, 1),
                (0, 11)..(0, 14),
                vec![symbol("x", 1, 1, vec![])],
            )
        };
        let shared = |child, row| symbol("shared", 4, 7, vec![symbol(child, row, row, vec![])]);
        let merge = |server_ids: [usize; 2], servers: [&Vec<DocumentSymbol>; 2]| {
            let data = DocumentSymbolsData {
                symbols: server_ids
                    .into_iter()
                    .zip(servers)
                    .map(|(server_id, symbols)| {
                        let mut items = Vec::new();
                        flatten_document_symbols(symbols, &snapshot, 0, &mut items);
                        (LanguageServerId(server_id), items)
                    })
                    .collect(),
                ..Default::default()
            };
            data.merged_symbols(&snapshot)
                .into_iter()
                .map(|item| (item.text.to_string(), item.depth))
                .collect::<Vec<_>>()
        };
        let rows = |rows: &[(&str, usize)]| {
            rows.iter()
                .map(|(text, depth)| (text.to_string(), *depth))
                .collect::<Vec<_>>()
        };

        for (case, first_server, second_server, expected) in [
            (
                "siblings that start inside a symbol do not adopt its children",
                vec![symbol(
                    "Demo",
                    0,
                    9,
                    vec![
                        symbol("word_count", 5, 5, vec![]),
                        symbol("original", 2, 2, vec![]),
                        symbol("__init__", 1, 5, vec![symbol("words", 3, 3, vec![])]),
                    ],
                )],
                vec![symbol("region", 2, 4, vec![])],
                vec![
                    ("Demo", 0),
                    ("__init__", 1),
                    ("words", 2),
                    ("original", 1),
                    ("word_count", 1),
                    ("region", 0),
                ],
            ),
            (
                "the innermost reported parent keeps the children from both servers",
                vec![symbol("A", 0, 10, vec![shared("one", 5)])],
                vec![
                    symbol("B", 1, 9, vec![shared("two", 6)]),
                    symbol("closer but unrelated", 2, 8, vec![]),
                ],
                vec![
                    ("A", 0),
                    ("B", 0),
                    ("shared", 1),
                    ("one", 2),
                    ("two", 2),
                    ("closer but unrelated", 0),
                ],
            ),
            (
                "of parents that start together, the one that ends first is innermost",
                vec![symbol(
                    "Root",
                    0,
                    11,
                    vec![
                        symbol("P", 0, 10, vec![shared("one", 5)]),
                        symbol("P", 0, 9, vec![shared("two", 6)]),
                    ],
                )],
                vec![],
                vec![
                    ("Root", 0),
                    ("P", 1),
                    ("P", 1),
                    ("shared", 2),
                    ("one", 3),
                    ("two", 3),
                ],
            ),
            (
                "a declaration can appear at several nesting levels",
                vec![symbol("A", 0, 10, vec![symbol("shared", 4, 5, vec![])])],
                vec![symbol("shared", 4, 5, vec![])],
                vec![("A", 0), ("shared", 1), ("shared", 0)],
            ),
            (
                "declarations named at different positions stay separate",
                vec![symbol("A", 0, 2, vec![])],
                vec![make_symbol(
                    "A",
                    lsp::SymbolKind::MODULE,
                    (0, 0)..(2, 1),
                    (1, 0)..(1, 1),
                    vec![],
                )],
                vec![("A", 0), ("A", 0)],
            ),
            (
                "names that only differ outside of the displayed text are the same declaration",
                vec![foo("Foo")],
                vec![foo("struct Foo")],
                vec![("pub struct Foo", 0), ("x", 1)],
            ),
        ] {
            for server_ids in [[0, 1], [1, 0]] {
                assert_eq!(
                    merge(server_ids, [&first_server, &second_server]),
                    rows(&expected),
                    "{case}, server IDs: {server_ids:?}"
                );
            }
        }

        let first_server = vec![symbol("A", 0, 10, vec![shared("one", 5)])];
        let second_server = vec![symbol("B", 0, 10, vec![shared("two", 6)])];
        for id in 0..8 {
            for (server_ids, parents) in [([id, id + 1], ["A", "B"]), ([id + 1, id], ["B", "A"])] {
                assert_eq!(
                    merge(server_ids, [&first_server, &second_server]),
                    rows(&[
                        (parents[0], 0),
                        ("shared", 1),
                        ("one", 2),
                        ("two", 2),
                        (parents[1], 0),
                    ]),
                    "the first server should win between equal parents, server IDs: {server_ids:?}"
                );
            }
        }
    }

    #[gpui::test]
    async fn test_fetch_document_symbols_merges_fresh_and_cached_symbols(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(
            util::path!("/root"),
            serde_json::json!({ "lib.rs": "-\n".repeat(5) }),
        )
        .await;
        let project = crate::Project::test(fs, [util::path!("/root").as_ref()], cx).await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        languages.add(language::rust_lang());

        let request_count = Arc::new(AtomicUsize::new(0));
        let mut servers = languages.register_fake_lsp(
            "Rust",
            language::FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    document_symbol_provider: Some(lsp::OneOf::Left(true)),
                    ..Default::default()
                },
                initializer: Some(Box::new({
                    let request_count = request_count.clone();
                    move |server| {
                        let request_count = request_count.clone();
                        server
                                .set_request_handler::<lsp::request::DocumentSymbolRequest, _, _>(
                                    move |_, _| {
                                        request_count.fetch_add(1, atomic::Ordering::SeqCst);
                                        let symbol = |name: &str, start_row, end_row, children| {
                                            #[allow(deprecated)]
                                            lsp::DocumentSymbol {
                                                name: name.to_string(),
                                                detail: None,
                                                kind: lsp::SymbolKind::FUNCTION,
                                                tags: None,
                                                deprecated: None,
                                                range: lsp::Range::new(
                                                    lsp::Position::new(start_row, 0),
                                                    lsp::Position::new(end_row, 1),
                                                ),
                                                selection_range: lsp::Range::new(
                                                    lsp::Position::new(start_row, 0),
                                                    lsp::Position::new(start_row, 1),
                                                ),
                                                children,
                                            }
                                        };
                                        let symbols = vec![
                                            symbol("sibling", 1, 1, None),
                                            symbol(
                                                "parent",
                                                0,
                                                3,
                                                Some(vec![symbol("child", 2, 2, None)]),
                                            ),
                                        ];
                                        async move {
                                            Ok(Some(lsp::DocumentSymbolResponse::Nested(symbols)))
                                        }
                                    },
                                );
                    }
                })),
                ..Default::default()
            },
        );

        let (buffer, _lsp_handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(util::path!("/root/lib.rs"), cx)
            })
            .await
            .unwrap();
        let _server = servers.next().await.unwrap();
        cx.run_until_parked();

        let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
        for source in ["server", "cache"] {
            let symbols = lsp_store
                .update(cx, |lsp_store, cx| {
                    lsp_store.fetch_document_symbols(&buffer, cx)
                })
                .await;
            assert_eq!(
                symbols
                    .iter()
                    .map(|item| (item.text.as_str(), item.depth))
                    .collect::<Vec<_>>(),
                [("parent", 0), ("child", 1), ("sibling", 0)],
                "symbols from the {source}"
            );
            assert_eq!(request_count.load(atomic::Ordering::SeqCst), 1);
        }
    }
}
