use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, ensure};
use db::{
    query,
    sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
    sqlez_macros::sql,
};
use gpui::{App, AppContext, Context, Entity, Task, WeakEntity, Window};
use project::Project;

use super::KiCadDocument;
use crate::{
    Item, ItemId, SerializableItem, WorkbenchKind, Workspace, WorkspaceDb, WorkspaceId,
    delete_unloaded_items,
};

struct KiCadDocumentDb(ThreadSafeConnection);

impl Domain for KiCadDocumentDb {
    const NAME: &str = stringify!(KiCadDocumentDb);
    const MIGRATIONS: &[&str] = &[sql!(
        CREATE TABLE kicad_documents (
            workspace_id INTEGER NOT NULL,
            item_id INTEGER NOT NULL,
            path BLOB NOT NULL,
            PRIMARY KEY(workspace_id, item_id),
            FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
        ) STRICT;
    )];
}

db::static_connection!(KiCadDocumentDb, [WorkspaceDb]);

impl KiCadDocumentDb {
    query! {
        async fn save_path(workspace_id: WorkspaceId, item_id: ItemId, path: Arc<Path>) -> Result<()> {
            INSERT OR REPLACE INTO kicad_documents(workspace_id, item_id, path)
            VALUES (?, ?, ?)
        }
    }

    query! {
        fn get_path(workspace_id: WorkspaceId, item_id: ItemId) -> Result<Option<PathBuf>> {
            SELECT path FROM kicad_documents WHERE workspace_id = ? AND item_id = ?
        }
    }
}

impl SerializableItem for KiCadDocument {
    fn serialized_item_kind() -> &'static str {
        "KiCadDocument"
    }

    fn deserialize(
        project: Entity<Project>,
        _workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let db = KiCadDocumentDb::global(cx);
        let path = cx.background_spawn(async move { db.get_path(workspace_id, item_id) });
        window.spawn(cx, async move |cx| {
            let path = path.await?.context("No saved KiCad document path")?;
            ensure!(
                path.is_absolute()
                    && WorkbenchKind::ElectricalCad.accepts_extension(
                        path.extension().and_then(|extension| extension.to_str())
                    ),
                "Invalid KiCad document path: {}",
                path.display()
            );
            cx.update(|_, cx| {
                ensure!(
                    project.read(cx).is_local(),
                    "KiCad requires a local project"
                );
                // Resolve by worktree root, not by entry: missing files still need a tab.
                let project_path = project
                    .read(cx)
                    .project_path_for_absolute_path(&path, cx)
                    .with_context(|| {
                        format!("KiCad document outside project: {}", path.display())
                    })?;
                Ok(cx.new(|cx| Self::new(project, path, project_path, cx)))
            })?
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        // A path can reopen the saved design, but cannot recover an inspector draft.
        if closing && self.is_dirty(cx) {
            return None;
        }
        let workspace_id = workspace.database_id()?;
        let db = KiCadDocumentDb::global(cx);
        let path = self.abs_path.clone();
        Some(cx.background_spawn(async move { db.save_path(workspace_id, item_id, path).await }))
    }

    fn should_serialize(&self, _event: &Self::Event) -> bool {
        false
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let db = KiCadDocumentDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "kicad_documents", &db, cx)
    }
}
