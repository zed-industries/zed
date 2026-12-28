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

use workspace::{ItemId, SerializableItem, Workspace, WorkspaceDb, WorkspaceId};

use crate::{WorkbenchCanvas, WorkbenchView};

struct DesignViewDb(ThreadSafeConnection);

impl Domain for DesignViewDb {
    const NAME: &str = stringify!(DesignViewDb);
    const MIGRATIONS: &[&str] = &[
        sql!(
            CREATE TABLE design_views (
                workspace_id INTEGER NOT NULL,
                item_id INTEGER NOT NULL,
                path BLOB NOT NULL,
                PRIMARY KEY(workspace_id, item_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
            ) STRICT;
        ),
        sql!(
            ALTER TABLE design_views ADD COLUMN canvas TEXT NOT NULL DEFAULT "DesignView";
        ),
    ];
}

db::static_connection!(DesignViewDb, [WorkspaceDb]);

impl DesignViewDb {
    query! {
        async fn save_path(workspace_id: WorkspaceId, item_id: ItemId, canvas: &'static str, path: Arc<Path>) -> Result<()> {
            INSERT OR REPLACE INTO design_views(workspace_id, item_id, canvas, path)
            VALUES (?, ?, ?, ?)
        }
    }

    query! {
        fn get_path(workspace_id: WorkspaceId, item_id: ItemId) -> Result<Option<PathBuf>> {
            SELECT path FROM design_views WHERE workspace_id = ? AND item_id = ?
        }
    }

    query! {
        fn items(workspace_id: WorkspaceId, canvas: &'static str) -> Result<Vec<ItemId>> {
            SELECT item_id FROM design_views WHERE workspace_id = ? AND canvas = ?
        }
    }

    query! {
        async fn delete_item(workspace_id: WorkspaceId, item_id: ItemId) -> Result<()> {
            DELETE FROM design_views WHERE workspace_id = ? AND item_id = ?
        }
    }
}

impl<C: WorkbenchCanvas> SerializableItem for WorkbenchView<C> {
    fn serialized_item_kind() -> &'static str {
        C::NAME
    }

    fn deserialize(
        project: Entity<Project>,
        _workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let db = DesignViewDb::global(cx);
        let path = cx.background_spawn(async move { db.get_path(workspace_id, item_id) });
        window.spawn(cx, async move |cx| {
            let path = path.await?.context("No saved design path")?;
            ensure!(
                path.is_absolute()
                    && C::DISCIPLINE.kind.accepts_extension(
                        path.extension().and_then(|extension| extension.to_str())
                    ),
                "Invalid design path: {}",
                path.display()
            );
            cx.update(|_, cx| {
                ensure!(
                    project.read(cx).is_local(),
                    "{} requires a local project",
                    C::DISCIPLINE.kind.title()
                );
                // Resolve by worktree root, not by entry: missing files still need a tab.
                let project_path = project
                    .read(cx)
                    .project_path_for_absolute_path(&path, cx)
                    .with_context(|| format!("Design outside project: {}", path.display()))?;
                Ok(cx.new(|cx| Self::new(project, path, project_path, cx)))
            })?
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let db = DesignViewDb::global(cx);
        let path = self.design().read(cx).abs_path().clone();
        Some(cx.background_spawn(async move {
            db.save_path(workspace_id, item_id, C::NAME, path).await
        }))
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
        let db = DesignViewDb::global(cx);
        // The table has the designs of all workbenches. Each cleans up its own.
        cx.background_spawn(async move {
            for item in db.items(workspace_id, C::NAME)? {
                if !alive_items.contains(&item) {
                    db.delete_item(workspace_id, item).await?;
                }
            }
            Ok(())
        })
    }
}
