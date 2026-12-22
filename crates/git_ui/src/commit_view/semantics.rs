use anyhow::Result;
use collections::{HashMap, HashSet};
use editor::{GotoDefinitionKind, SemanticsProvider};
use futures::{FutureExt as _, StreamExt as _, channel::mpsc};
use git::repository::RepoPath;
use gpui::{App, AppContext as _, AsyncApp, Entity, Task};
use language::{
    Anchor, Bias, Buffer, BufferId, CharKind, LanguageServerId, Point, TextBufferSnapshot,
    ToPoint as _,
};
use lsp::{HoverProviderCapability, OneOf, ServerCapabilities};
use project::{
    Hover, Location, LocationLink, Project, Symbol,
    git_store::Repository,
    lsp_store::{OpenLspBufferHandle, SymbolLocation},
};
use std::{
    cell::RefCell,
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};
use util::ResultExt;

const LANGUAGE_SERVER_START_TIMEOUT: Duration = Duration::from_secs(5);

/// Maps an immutable commit buffer to the current workspace, keeping only the last file open.
#[derive(Clone)]
pub(super) struct CommitViewSemanticsProvider {
    project: Entity<Project>,
    repository: Entity<Repository>,
    last_file: Rc<RefCell<Option<WorkspaceFile>>>,
    /// When to stop waiting for each server that was seen starting. Kept across requests, so that
    /// canceling one doesn't restart the wait.
    start_deadlines: Rc<RefCell<HashMap<LanguageServerId, Instant>>>,
}

struct WorkspaceFile {
    source: BufferId,
    buffer: Entity<Buffer>,
    snapshot: TextBufferSnapshot,
    changes: Vec<(Range<u32>, Range<u32>)>,
    registration: OpenLspBufferHandle,
}

/// Where a commit position is in the workspace. Keeps the workspace file registered with its
/// language servers, since another request can replace the cached file.
#[derive(Default)]
struct WorkspacePosition {
    mapped: Option<(Entity<Buffer>, Anchor)>,
    file: Option<(Entity<Buffer>, OpenLspBufferHandle)>,
}

type CapabilityCheck = fn(&ServerCapabilities) -> bool;

impl SemanticsProvider for CommitViewSemanticsProvider {
    fn prefer_definition_picker(&self) -> bool {
        true
    }

    fn hover(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<Hover>>>> {
        let origin = source_word(buffer, position, cx)?;
        let workspace_position = self.workspace_position(buffer, position, cx);
        let this = self.clone();
        Some(cx.spawn(async move |cx| {
            let project = &this.project;
            let WorkspacePosition { mapped, file } = workspace_position.await;
            if let Some((file, _)) = &file {
                let required: &[CapabilityCheck] = if mapped.is_some() {
                    &[supports_hover]
                } else {
                    &[supports_workspace_symbols, supports_hover]
                };
                this.wait_for_language_servers(file, required, cx).await;
            }
            let (buffer, position, _registration) = if let Some((buffer, position)) = mapped {
                (buffer, position, None)
            } else {
                let symbols = workspace_symbols(project, &origin, cx).await.log_err()?;
                let [symbol] = symbols.as_slice() else {
                    return None;
                };
                let target = symbol_location(project, symbol, cx).await.log_err()??;
                let registration = project.update(cx, |project, cx| {
                    project.register_buffer_with_language_servers(&target.buffer, cx)
                });
                (target.buffer, target.range.start, Some(registration))
            };
            let mut hovers = project
                .update(cx, |project, cx| project.hover(&buffer, position, cx))
                .await?;
            for hover in &mut hovers {
                hover.range = Some(origin.range.clone());
            }
            Some(hovers)
        }))
    }

    fn definitions(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        kind: GotoDefinitionKind,
        cx: &mut App,
    ) -> Option<Task<Result<Option<Vec<LocationLink>>>>> {
        if kind != GotoDefinitionKind::Symbol {
            return None;
        }
        let origin = source_word(buffer, position, cx)?;
        let workspace_position = self.workspace_position(buffer, position, cx);
        let this = self.clone();
        Some(cx.spawn(async move |cx| {
            let project = &this.project;
            let WorkspacePosition { mapped, file } = workspace_position.await;
            if let Some((file, _)) = &file {
                let required: CapabilityCheck = if mapped.is_some() {
                    supports_definitions
                } else {
                    supports_workspace_symbols
                };
                this.wait_for_language_servers(file, &[required], cx).await;
            }
            if let Some((buffer, position)) = mapped {
                let mut links = project
                    .update(cx, |project, cx| project.definitions(&buffer, position, cx))
                    .await?;
                for link in links.iter_mut().flatten() {
                    link.origin = Some(origin.clone());
                }
                return Ok(links);
            }
            let symbols = workspace_symbols(project, &origin, cx).await?;
            let mut links = Vec::new();
            // Cmd-hover also requests definitions. Bound the number of files opened for common names.
            for symbol in symbols.into_iter().take(100) {
                if let Some(target) = symbol_location(project, &symbol, cx).await? {
                    links.push(LocationLink {
                        origin: Some(origin.clone()),
                        target,
                    });
                }
            }
            Ok(Some(links))
        }))
    }
}

fn supports_hover(capabilities: &ServerCapabilities) -> bool {
    !matches!(
        capabilities.hover_provider,
        None | Some(HoverProviderCapability::Simple(false))
    )
}

fn supports_definitions(capabilities: &ServerCapabilities) -> bool {
    !matches!(
        capabilities.definition_provider,
        None | Some(OneOf::Left(false))
    )
}

fn supports_workspace_symbols(capabilities: &ServerCapabilities) -> bool {
    !matches!(
        capabilities.workspace_symbol_provider,
        None | Some(OneOf::Left(false))
    )
}

fn source_word(buffer: &Entity<Buffer>, position: Anchor, cx: &App) -> Option<Location> {
    let buffer_ref = buffer.read(cx);
    if !buffer_ref.file()?.can_open() {
        return None;
    }
    let snapshot = buffer_ref.snapshot();
    let (range, kind) = snapshot.surrounding_word(position, None);
    (kind == Some(CharKind::Word)).then(|| Location {
        buffer: buffer.clone(),
        range: snapshot.anchor_range_inside(range),
    })
}

async fn workspace_symbols(
    project: &Entity<Project>,
    origin: &Location,
    cx: &mut AsyncApp,
) -> Result<Vec<Symbol>> {
    let name = origin.buffer.read_with(cx, |buffer, _| {
        buffer
            .text_for_range(origin.range.clone())
            .collect::<String>()
    });
    let symbols = project
        .update(cx, |project, cx| project.symbols(&name, cx))
        .await?;
    let mut seen = HashSet::default();
    Ok(project.read_with(cx, |project, cx| {
        symbols
            .into_iter()
            .filter(|symbol| {
                let SymbolLocation::InProject(path) = &symbol.path else {
                    return false;
                };
                // Files opened from outside the workspace have invisible worktrees.
                symbol.name == name
                    && project
                        .worktree_for_id(path.worktree_id, cx)
                        .is_some_and(|worktree| worktree.read(cx).is_visible())
                    && seen.insert((path.clone(), symbol.range.start))
            })
            .collect()
    }))
}

async fn symbol_location(
    project: &Entity<Project>,
    symbol: &Symbol,
    cx: &mut AsyncApp,
) -> Result<Option<Location>> {
    let buffer = project
        .update(cx, |project, cx| project.open_buffer_for_symbol(symbol, cx))
        .await?;
    let range = buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        let start = snapshot.clip_point_utf16(symbol.range.start, Bias::Left);
        let end = snapshot.clip_point_utf16(symbol.range.end, Bias::Right);
        if start > end {
            return None;
        }
        let start = snapshot.point_utf16_to_offset(start);
        let end = snapshot.point_utf16_to_offset(end);
        // Some servers return a point, others the whole declaration. Don't hover a
        // different identifier if the index is stale or the name is a substring.
        let end = end
            .max(start.saturating_add(symbol.name.len()))
            .min(snapshot.len());
        let end = snapshot.clip_offset(end, Bias::Right);
        let text = snapshot
            .chars_for_range(start..end)
            .take(512)
            .collect::<String>();
        text.match_indices(&symbol.name).find_map(|(offset, name)| {
            let range = start + offset..start + offset + name.len();
            (snapshot.surrounding_word(range.start, None).0 == range)
                .then(|| snapshot.anchor_range_inside(range))
        })
    });
    Ok(range.map(|range| Location { buffer, range }))
}

impl CommitViewSemanticsProvider {
    pub(super) fn new(project: Entity<Project>, repository: Entity<Repository>) -> Self {
        Self {
            project,
            repository,
            last_file: Default::default(),
            start_deadlines: Default::default(),
        }
    }

    fn workspace_position(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Task<WorkspacePosition> {
        let source = buffer.read(cx);
        let Some(file) = source.file().filter(|file| file.can_open()) else {
            return Task::ready(WorkspacePosition::default());
        };
        let path = RepoPath::from_rel_path(file.path());
        let Some(path) = self
            .repository
            .read(cx)
            .repo_path_to_project_path(&path, cx)
        else {
            return Task::ready(WorkspacePosition::default());
        };
        let source = source.text_snapshot();
        let point = position.to_point(&source);
        let project = self.project.read(cx);
        if let Some(current) = project.get_open_buffer(&path, cx) {
            if let Some(file) = self.last_file.borrow().as_ref()
                && file.source == source.remote_id()
                && file.buffer == current
                && file.snapshot.version() == current.read(cx).as_text_snapshot().version()
            {
                return Task::ready(WorkspacePosition {
                    mapped: file.position(point),
                    file: Some((current, file.registration.clone())),
                });
            }
        } else if !project
            .entry_for_path(&path, cx)
            .is_some_and(|entry| entry.is_file())
        {
            return Task::ready(WorkspacePosition::default());
        }

        let current = self
            .project
            .update(cx, |project, cx| project.open_buffer(path, cx));
        let this = self.clone();
        cx.spawn(async move |cx| {
            let Some(buffer) = current.await.log_err() else {
                return WorkspacePosition::default();
            };
            let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
            let registration = this.project.update(cx, |project, cx| {
                project.register_buffer_with_language_servers(&buffer, cx)
            });
            let source_id = source.remote_id();
            let changes = cx
                .background_spawn({
                    let snapshot = snapshot.clone();
                    async move { buffer_diff::changed_row_ranges(&source.text(), &snapshot.text()) }
                })
                .await;
            let is_current = buffer.read_with(cx, |buffer, _| {
                buffer.as_text_snapshot().version() == snapshot.version()
            });
            let mapped = if is_current {
                let file = WorkspaceFile {
                    source: source_id,
                    buffer: buffer.clone(),
                    snapshot,
                    changes,
                    registration: registration.clone(),
                };
                let mapped = file.position(point);
                this.last_file.replace(Some(file));
                mapped
            } else {
                None
            };
            WorkspacePosition {
                mapped,
                file: Some((buffer, registration)),
            }
        })
    }

    /// Registering a buffer can start its language servers, and requests skip servers that are
    /// still starting. Waits until running servers have all `required` capabilities.
    async fn wait_for_language_servers(
        &self,
        buffer: &Entity<Buffer>,
        required: &[CapabilityCheck],
        cx: &mut AsyncApp,
    ) {
        if self.remaining_wait(buffer, required, cx).is_none() {
            return;
        }
        let (server_changed, mut server_changes) = mpsc::unbounded();
        let _subscription = cx.subscribe(&self.project, move |_, event, _| {
            if matches!(
                event,
                project::Event::LanguageServerAdded(..)
                    | project::Event::LanguageServerBufferRegistered { .. }
                    | project::Event::LanguageServerRemoved(..)
            ) {
                server_changed.unbounded_send(()).ok();
            }
        });
        while let Some(remaining) = self.remaining_wait(buffer, required, cx) {
            let mut timeout = cx.background_executor().timer(remaining).fuse();
            futures::select_biased! {
                _ = server_changes.next() => {}
                _ = timeout => {}
            }
        }
    }

    /// How long starting servers can still delay a request, or `None` if it can be sent now.
    /// Always `None` for remote projects, where the host starts the servers.
    fn remaining_wait(
        &self,
        buffer: &Entity<Buffer>,
        required: &[CapabilityCheck],
        cx: &mut AsyncApp,
    ) -> Option<Duration> {
        let now = cx.background_executor().now();
        let lsp_store = self.project.read_with(cx, |project, _| project.lsp_store());
        buffer.update(cx, |buffer, cx| {
            lsp_store.update(cx, |lsp_store, cx| {
                let running = lsp_store
                    .running_language_servers_for_local_buffer(buffer, cx)
                    .map(|(_, server)| server.capabilities())
                    .collect::<Vec<_>>();
                if required.iter().all(|supports| running.iter().any(supports)) {
                    return None;
                }
                let mut start_deadlines = self.start_deadlines.borrow_mut();
                lsp_store
                    .language_servers_for_local_buffer(buffer, cx)
                    .into_iter()
                    .filter(|id| lsp_store.language_server_for_id(*id).is_none())
                    .map(|id| {
                        start_deadlines
                            .entry(id)
                            .or_insert(now + LANGUAGE_SERVER_START_TIMEOUT)
                            .saturating_duration_since(now)
                    })
                    .max()
                    .filter(|remaining| !remaining.is_zero())
            })
        })
    }
}

impl WorkspaceFile {
    fn position(&self, point: Point) -> Option<(Entity<Buffer>, Anchor)> {
        let row = workspace_row(&self.changes, point.row)?;
        let point = Point::new(row, point.column);
        if self.snapshot.clip_point(point, Bias::Left) != point {
            return None;
        }
        Some((self.buffer.clone(), self.snapshot.anchor_before(point)))
    }
}

fn workspace_row(changes: &[(Range<u32>, Range<u32>)], row: u32) -> Option<u32> {
    let count = changes.partition_point(|(before, _)| before.start <= row);
    let Some((before, after)) = changes[..count].last() else {
        return Some(row);
    };
    Some(after.end + row.checked_sub(before.end)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commit_view::GitBlob;
    use gpui::TestAppContext;
    use language::OffsetRangeExt as _;
    use project::FakeFs;
    use serde_json::json;
    use settings::SettingsStore;
    use std::sync::Arc;
    use util::path;

    async fn setup(
        cx: &mut TestAppContext,
    ) -> (CommitViewSemanticsProvider, Entity<Buffer>, Anchor) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".git": {}, "main.rs": "fn load() {}\nfn main() { load(); }\n" }),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("test repository")
        });
        let path = RepoPath::new("main.rs").expect("valid path");
        let worktree_id = repository.read_with(cx, |repository, cx| {
            repository
                .repo_path_to_project_path(&path, cx)
                .expect("project path")
                .worktree_id
        });
        let source = cx.new(|cx| {
            let mut buffer = Buffer::local("fn main() { load(); }\n", cx);
            buffer.file_updated(
                Arc::new(GitBlob {
                    path,
                    worktree_id,
                    is_deleted: false,
                    is_binary: false,
                    display_name: "abc1234 - main.rs".into(),
                }),
                cx,
            );
            buffer
        });
        let position = source.read_with(cx, |buffer, _| buffer.anchor_before(13));
        (
            CommitViewSemanticsProvider::new(project, repository),
            source,
            position,
        )
    }

    async fn start_server(
        provider: &CommitViewSemanticsProvider,
        cx: &mut TestAppContext,
    ) -> (lsp::FakeLanguageServer, OpenLspBufferHandle) {
        let mut servers = register_server(provider, |_| {}, cx);
        let (_, registration) = provider
            .project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/project/main.rs"), cx)
            })
            .await
            .expect("open workspace file");
        let server = servers.next().await.expect("start language server");
        cx.run_until_parked();
        (server, registration)
    }

    fn register_server(
        provider: &CommitViewSemanticsProvider,
        initializer: impl Fn(&mut lsp::FakeLanguageServer) + Send + Sync + 'static,
        cx: &mut TestAppContext,
    ) -> mpsc::UnboundedReceiver<lsp::FakeLanguageServer> {
        let languages = provider
            .project
            .read_with(cx, |project, _| project.languages().clone());
        languages.add(language::rust_lang());
        languages.register_fake_lsp(
            "Rust",
            language::FakeLspAdapter {
                capabilities: lookup_capabilities(),
                initializer: Some(Box::new(initializer)),
                ..Default::default()
            },
        )
    }

    fn lookup_capabilities() -> lsp::ServerCapabilities {
        lsp::ServerCapabilities {
            definition_provider: Some(lsp::OneOf::Left(true)),
            workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
            hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
            ..Default::default()
        }
    }

    fn stall_startup(server: &mut lsp::FakeLanguageServer) {
        server.set_request_handler::<lsp::request::Initialize, _, _>(|_, _| {
            futures::future::pending()
        });
    }

    fn handle_lookups(server: &mut lsp::FakeLanguageServer) {
        server.set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
            Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                uri: params.text_document_position_params.text_document.uri,
                range: lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 7)),
            })))
        });
        server.set_request_handler::<lsp::request::HoverRequest, _, _>(|_, _| async move {
            Ok(Some(lsp::Hover {
                contents: lsp::HoverContents::Scalar(lsp::MarkedString::String("Load docs".into())),
                range: None,
            }))
        });
        server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>(|_, _| async move {
            Ok(Some(lsp::WorkspaceSymbolResponse::Flat(vec![symbol(
                "load", 0, 3,
            )])))
        });
    }

    #[gpui::test(iterations = 5)]
    async fn first_lookup_waits_for_the_language_server(cx: &mut TestAppContext) {
        for is_call_removed in [false, true] {
            for is_hover in [false, true] {
                let (provider, source, position) = setup(cx).await;
                let _servers = register_server(&provider, handle_lookups, cx);
                if is_call_removed {
                    source.update(cx, |buffer, cx| {
                        buffer.edit([(0..0, "/* removed */ ")], None, cx)
                    });
                }
                // Concurrent lookups each wait for the server.
                let count = if is_hover {
                    let [first, second] = [(); 2].map(|_| {
                        cx.update(|cx| provider.hover(&source, position, cx))
                            .expect("hover request")
                    });
                    let (first, second) = futures::join!(first, second);
                    [first, second].map(|hovers| hovers.expect("hover response").len())
                } else {
                    let [first, second] = [(); 2].map(|_| {
                        cx.update(|cx| {
                            provider.definitions(&source, position, GotoDefinitionKind::Symbol, cx)
                        })
                        .expect("definition request")
                    });
                    let (first, second) = futures::join!(first, second);
                    [first, second].map(|links| links.expect("response").expect("links").len())
                };
                assert_eq!(
                    count,
                    [1, 1],
                    "is_call_removed: {is_call_removed}, is_hover: {is_hover}"
                );
            }
        }
    }

    #[gpui::test]
    async fn unresponsive_server_delays_only_one_lookup(cx: &mut TestAppContext) {
        let (provider, source, position) = setup(cx).await;
        let _servers = register_server(&provider, stall_startup, cx);
        let lookup = |cx: &mut TestAppContext| {
            let task = cx
                .update(|cx| {
                    provider.definitions(&source, position, GotoDefinitionKind::Symbol, cx)
                })
                .expect("definition request");
            cx.run_until_parked();
            task
        };

        let first = lookup(cx);
        assert!(!first.is_ready());
        cx.executor().advance_clock(LANGUAGE_SERVER_START_TIMEOUT);
        cx.run_until_parked();
        assert!(first.is_ready());
        assert!(lookup(cx).is_ready());
    }

    #[gpui::test(iterations = 5)]
    async fn stalled_server_does_not_block_a_ready_one(cx: &mut TestAppContext) {
        for is_ready_server_capable in [true, false] {
            for is_call_removed in [false, true] {
                let (provider, source, position) = setup(cx).await;
                let _stalled_servers = register_server(&provider, stall_startup, cx);
                let languages = provider
                    .project
                    .read_with(cx, |project, _| project.languages().clone());
                let _ready_servers = languages.register_fake_lsp(
                    "Rust",
                    language::FakeLspAdapter {
                        name: "ready-server",
                        capabilities: if is_ready_server_capable {
                            lookup_capabilities()
                        } else {
                            lsp::ServerCapabilities {
                                hover_provider: Some(lsp::HoverProviderCapability::Simple(false)),
                                ..Default::default()
                            }
                        },
                        initializer: Some(Box::new(handle_lookups)),
                        ..Default::default()
                    },
                );
                if is_call_removed {
                    source.update(cx, |buffer, cx| {
                        buffer.edit([(0..0, "/* removed */ ")], None, cx)
                    });
                }
                let hover = |cx: &mut TestAppContext| {
                    let task = cx
                        .update(|cx| provider.hover(&source, position, cx))
                        .expect("hover request");
                    cx.run_until_parked();
                    task
                };

                if is_ready_server_capable {
                    let hovers = hover(cx).now_or_never().expect("no wait");
                    assert_eq!(hovers.expect("hover response").len(), 1);
                    let definitions = cx
                        .update(|cx| {
                            provider.definitions(&source, position, GotoDefinitionKind::Symbol, cx)
                        })
                        .expect("definition request");
                    cx.run_until_parked();
                    let links = definitions.now_or_never().expect("no wait");
                    assert_eq!(links.expect("response").expect("links").len(), 1);
                } else {
                    // Canceled requests count toward the timeout.
                    for _ in 0..2 {
                        assert!(!hover(cx).is_ready());
                        cx.executor()
                            .advance_clock(LANGUAGE_SERVER_START_TIMEOUT / 2);
                    }
                    assert!(hover(cx).is_ready());
                }
            }
        }
    }

    #[gpui::test]
    async fn symbols_outside_the_workspace_are_ignored(cx: &mut TestAppContext) {
        let (provider, source, position) = setup(cx).await;
        let (mut server, _registration) = start_server(&provider, cx).await;
        let fs = provider
            .project
            .read_with(cx, |project, _| project.fs().clone());
        fs.as_fake()
            .insert_tree(path!("/dependency"), json!({ "lib.rs": "fn load() {}\n" }))
            .await;
        let (_dependency, _) = provider
            .project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/dependency"), false, cx)
            })
            .await
            .expect("dependency worktree");
        source.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "/* removed */ ")], None, cx)
        });
        handle_lookups(&mut server);
        server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>(|_, _| async move {
            let mut dependency_symbol = symbol("load", 0, 3);
            dependency_symbol.location.uri =
                lsp::Uri::from_file_path(path!("/dependency/lib.rs")).expect("file URI");
            Ok(Some(lsp::WorkspaceSymbolResponse::Flat(vec![
                dependency_symbol,
                symbol("load", 0, 3),
            ])))
        });

        let links = cx
            .update(|cx| provider.definitions(&source, position, GotoDefinitionKind::Symbol, cx))
            .expect("definition request")
            .await
            .expect("lookup")
            .expect("matches");
        assert_eq!(links.len(), 1);
        let hovers = cx
            .update(|cx| provider.hover(&source, position, cx))
            .expect("hover request")
            .await;
        assert_eq!(hovers.expect("hover response").len(), 1);
    }

    #[gpui::test]
    async fn definition_uses_workspace_position_and_historical_origin(cx: &mut TestAppContext) {
        let (provider, source, position) = setup(cx).await;
        let (server, _registration) = start_server(&provider, cx).await;
        server.set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
            let params = params.text_document_position_params;
            assert_eq!(params.position, lsp::Position::new(1, 13));
            Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                uri: params.text_document.uri,
                range: lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 7)),
            })))
        });
        let links = cx
            .update(|cx| provider.definitions(&source, position, GotoDefinitionKind::Symbol, cx))
            .expect("definition request")
            .await
            .expect("definition response")
            .expect("definitions");
        let [link] = links.as_slice() else {
            panic!("expected one definition")
        };
        let origin = link.origin.as_ref().expect("historical origin");
        assert_eq!(origin.buffer, source);
        source.read_with(cx, |buffer, _| {
            assert_eq!(origin.range.to_offset(buffer), 12..16)
        });
        assert_ne!(link.target.buffer, source);
        link.target.buffer.read_with(cx, |buffer, _| {
            assert_eq!(link.target.range.to_offset(buffer), 3..7)
        });
    }

    #[gpui::test]
    async fn hover_highlights_the_call_in_the_commit(cx: &mut TestAppContext) {
        let (provider, source, position) = setup(cx).await;
        let (server, _registration) = start_server(&provider, cx).await;
        server.set_request_handler::<lsp::request::HoverRequest, _, _>(|params, _| async move {
            assert_eq!(
                params.text_document_position_params.position,
                lsp::Position::new(1, 13)
            );
            Ok(Some(lsp::Hover {
                contents: lsp::HoverContents::Scalar(lsp::MarkedString::String("Load docs".into())),
                range: Some(lsp::Range::new(
                    lsp::Position::new(1, 12),
                    lsp::Position::new(1, 16),
                )),
            }))
        });
        let hovers = cx
            .update(|cx| provider.hover(&source, position, cx))
            .expect("hover request")
            .await
            .expect("hover response");
        let [hover] = hovers.as_slice() else {
            panic!("expected one hover")
        };
        assert_eq!(hover.contents.first().expect("docs").text, "Load docs");
        source.read_with(cx, |buffer, _| {
            assert_eq!(
                hover.range.as_ref().expect("hover range").to_offset(buffer),
                12..16
            );
        });
    }

    #[gpui::test]
    async fn removed_call_uses_exact_workspace_symbols(cx: &mut TestAppContext) {
        let (provider, source, position) = setup(cx).await;
        let (server, _registration) = start_server(&provider, cx).await;
        let buffer = provider
            .project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/project/main.rs"), cx)
            })
            .await
            .expect("workspace file");
        buffer.update(cx, |buffer, cx| {
            buffer.edit(
                [(
                    0..buffer.len(),
                    "fn load() {}\nmod other { fn load() {} }\n",
                )],
                None,
                cx,
            );
        });
        let definitions = |cx: &mut TestAppContext| {
            cx.update(|cx| provider.definitions(&source, position, GotoDefinitionKind::Symbol, cx))
                .expect("definition request")
        };
        let hover = |cx: &mut TestAppContext| {
            cx.update(|cx| provider.hover(&source, position, cx))
                .expect("hover request")
        };
        server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>(|params, _| async move {
            assert_eq!(params.query, "load");
            Ok(Some(lsp::WorkspaceSymbolResponse::Flat(vec![
                symbol("load_file", 0, 3),
                symbol("load", 0, 3),
                symbol("load", 0, 3),
            ])))
        });
        server.set_request_handler::<lsp::request::HoverRequest, _, _>(|params, _| async move {
            assert_eq!(
                params.text_document_position_params.position,
                lsp::Position::new(0, 3)
            );
            Ok(Some(lsp::Hover {
                contents: lsp::HoverContents::Scalar(lsp::MarkedString::String("Load docs".into())),
                range: None,
            }))
        });
        let links = definitions(cx).await.expect("lookup").expect("matches");
        assert_eq!(links.len(), 1);
        assert_eq!(links.first().expect("definition").target.buffer, buffer);
        assert!(hover(cx).await.is_some());

        server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>(|_, _| async move {
            Ok(Some(lsp::WorkspaceSymbolResponse::Flat(vec![
                symbol("load", 0, 3),
                symbol("load", 1, 15),
            ])))
        });
        assert_eq!(
            definitions(cx)
                .await
                .expect("lookup")
                .expect("matches")
                .len(),
            2
        );
        assert!(hover(cx).await.is_none());

        server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>(|_, _| async move {
            Ok(Some(lsp::WorkspaceSymbolResponse::Flat(vec![symbol(
                "load_file",
                0,
                3,
            )])))
        });
        assert!(
            definitions(cx)
                .await
                .expect("lookup")
                .expect("matches")
                .is_empty()
        );
        assert!(hover(cx).await.is_none());
    }

    fn symbol(name: &str, row: u32, column: u32) -> lsp::SymbolInformation {
        #[allow(deprecated)]
        lsp::SymbolInformation {
            name: name.into(),
            kind: lsp::SymbolKind::FUNCTION,
            tags: None,
            deprecated: None,
            container_name: None,
            location: lsp::Location::new(
                lsp::Uri::from_file_path(path!("/project/main.rs")).expect("file URI"),
                lsp::Range::new(
                    lsp::Position::new(row, column),
                    lsp::Position::new(row, column + name.len() as u32),
                ),
            ),
        }
    }

    #[gpui::test]
    async fn mapping_tracks_unsaved_changes(cx: &mut TestAppContext) {
        let (provider, source, position) = setup(cx).await;
        let resolve = |cx: &mut TestAppContext| {
            cx.update(|cx| provider.workspace_position(&source, position, cx))
        };
        let (buffer, mapped) = resolve(cx).await.mapped.expect("unchanged call");
        buffer.update(cx, |buffer, cx| {
            assert_eq!(mapped.to_point(buffer), Point::new(1, 13));
            buffer.edit([(0..0, "// comment\n")], None, cx);
        });
        let (buffer, mapped) = resolve(cx).await.mapped.expect("shifted call");
        buffer.update(cx, |buffer, cx| {
            assert_eq!(mapped.to_point(buffer), Point::new(2, 13));
            buffer.edit([(Point::new(2, 12)..Point::new(2, 16), "other")], None, cx);
        });
        assert!(resolve(cx).await.mapped.is_none());
    }

    #[test]
    fn only_unchanged_rows_map_to_the_workspace() {
        let changes = buffer_diff::changed_row_ranges(
            "a\nb\nc\nd\ne\nf\n",
            "a\ninserted\nb\nchanged\nd\nf\n",
        );
        assert_eq!(
            (0..6)
                .map(|row| workspace_row(&changes, row))
                .collect::<Vec<_>>(),
            [Some(0), Some(2), None, Some(4), None, Some(5)]
        );
        assert_eq!(workspace_row(&[], 3), Some(3));
    }
}
