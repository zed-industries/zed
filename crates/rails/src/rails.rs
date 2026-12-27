mod association_dialog;
mod attachment_dialog;
mod attribute_dialog;
mod broadcast_dialog;
mod bundle_add_dialog;
mod callback_dialog;
mod combo_box;
mod command_picker;
mod composed_of_dialog;
mod config_editor;
mod controller_action;
mod controller_generator_dialog;
mod credentials_editor;
mod css;
mod database_editor;
mod declarations;
mod delegated_type_dialog;
mod destroy_dialog;
mod dockerfile_editor;
mod encryption_dialog;
mod enum_dialog;
mod erb_editor;
mod fixtures_editor;
mod gemfile_editor;
mod gemfile_lock_editor;
mod generator_form;
mod github_editor;
mod gitignore_editor;
mod jbuilder_editor;
mod kamal;
mod list_editor;
mod locale_editor;
mod migration_generator_dialog;
mod mise_editor;
mod model_callbacks_dialog;
mod model_generator_dialog;
mod nested_attributes_dialog;
mod new_project;
mod normalization_dialog;
mod options_dialog;
mod project_facts;
mod property_catalog;
mod puma_editor;
mod rich_text_dialog;
mod routes_dialog;
mod routes_editor;
mod ruby_calls_editor;
mod ruby_version_editor;
mod schema_editor;
mod scope_dialog;
mod secure_password_dialog;
mod secure_token_dialog;
mod serialize_dialog;
mod settings_layout;
mod store_dialog;
mod test_tasks;
mod token_for_dialog;
mod validation_dialog;
mod yaml_file_editor;

use std::any::TypeId;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::future::Future;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::rc::Rc;

use anyhow::{Result, anyhow};
use editor::Editor;
use gpui::{
    App, Context, DispatchPhase, Global, Menu, MenuItem, PromptLevel, Task, WeakEntity, Window,
};
use task::{HideStrategy, RevealStrategy, RevealTarget, SaveStrategy, SpawnInTerminal, TaskId};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use bundle_add_dialog::BundleAddDialog;
pub use bundle_add_dialog::{BundleAddOptions, GemGroup};
use command_picker::{AccessoryCommand, KamalInput};
pub use command_picker::{Migration, MigrationDirection, parse_migration_file_name};
pub use new_project::{CssFramework, Database, JavaScriptBundler, RailsNewOptions, SkipOption};
use routes_dialog::RoutesDialog;
pub use routes_dialog::RoutesOptions;

/// What the Rails project in the active window has installed, so the Run menu
/// disables the commands it can't run. `None` outside a Rails project and
/// before one is read, when every command is enabled.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectTools(Option<InstalledTools>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct InstalledTools {
    /// Every gem in `Gemfile.lock`, dependencies included.
    gems: BTreeSet<String>,
    /// Whether `config/deploy.yml` exists, so Kamal is set up even without its gem.
    kamal_config: bool,
}

impl Global for ProjectTools {}

impl InstalledTools {
    /// Whether the menu action named `action_name`, such as
    /// `rails::TailwindBuild`, can run here: the gem that adds its command is
    /// in the bundle.
    fn allows(&self, action_name: &str) -> bool {
        if action_name.starts_with("kamal::") {
            return self.kamal_config || self.gems.contains("kamal");
        }
        let Some(action) = action_name.strip_prefix("rails::") else {
            return true;
        };
        required_gem(action).is_none_or(|gem| self.gems.contains(gem))
    }
}

/// The gem that adds the Rails command behind a `rails::` menu action.
fn required_gem(action: &str) -> Option<&'static str> {
    let gem = match action {
        "SolidQueueStart" | "SolidQueueCheck" | "SolidQueueUpdate" | "InstallSolidQueue" => {
            "solid_queue"
        }
        "InstallSolidCache" => "solid_cache",
        "InstallSolidCable" => "solid_cable",
        "TailwindBuild" | "TailwindWatch" | "TailwindClobber" | "TailwindEngines"
        | "TailwindUpgrade" | "InstallTailwind" => "tailwindcss-rails",
        "DartSassBuild" | "DartSassWatch" | "DartSassClobber" | "InstallDartSass" => {
            "dartsass-rails"
        }
        "JavascriptBuild"
        | "JavascriptClobber"
        | "JavascriptInstall"
        | "InstallJavascriptBun"
        | "InstallJavascriptEsbuild"
        | "InstallJavascriptRollup"
        | "InstallJavascriptWebpack" => "jsbundling-rails",
        "CssBuild"
        | "CssClobber"
        | "CssInstall"
        | "InstallCssTailwind"
        | "InstallCssBootstrap"
        | "InstallCssBulma"
        | "InstallCssPostcss"
        | "InstallCssSass" => "cssbundling-rails",
        "InstallTurbo" | "InstallTurboImportmap" | "InstallTurboBun" | "InstallTurboNode" => {
            "turbo-rails"
        }
        "InstallStimulus"
        | "InstallStimulusImportmap"
        | "InstallStimulusBun"
        | "InstallStimulusNode"
        | "StimulusManifestDisplay"
        | "StimulusManifestUpdate" => "stimulus-rails",
        "InstallImportmap" => "importmap-rails",
        _ => return None,
    };
    Some(gem)
}

/// Disables in `menus` the Rails and Kamal commands the active project can't
/// run, and the submenus with none it can.
pub fn disable_unavailable_commands(menus: &mut [Menu], cx: &App) {
    let Some(tools) = cx
        .try_global::<ProjectTools>()
        .and_then(|tools| tools.0.as_ref())
    else {
        return;
    };
    for menu in menus {
        disable_unavailable_items(&mut menu.items, tools);
    }
}

/// Disables the items of `items` that can't run, and returns whether any
/// item still can.
fn disable_unavailable_items(items: &mut [MenuItem], tools: &InstalledTools) -> bool {
    let mut any_enabled = false;
    for item in items {
        match item {
            MenuItem::Action {
                action, disabled, ..
            } => {
                if !tools.allows(action.name()) {
                    *disabled = true;
                }
                any_enabled |= !*disabled;
            }
            MenuItem::Submenu(menu) => {
                if !disable_unavailable_items(&mut menu.items, tools) {
                    menu.disabled = true;
                }
                any_enabled |= !menu.disabled;
            }
            MenuItem::SystemMenu(_) => any_enabled = true,
            MenuItem::Separator => {}
        }
    }
    any_enabled
}

/// Keeps `ProjectTools` on the project in the active window: read when the
/// window becomes active, and again when its Gemfile.lock or Kamal config
/// changes.
fn watch_project_tools(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    refresh_project_tools(workspace, window, cx);
    cx.observe_window_activation(window, |workspace, window, cx| {
        if window.is_window_active() {
            refresh_project_tools(workspace, window, cx);
        }
    })
    .detach();
    let project = workspace.project().clone();
    cx.subscribe_in(&project, window, |workspace, _, event, window, cx| {
        let changed = match event {
            project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_) => true,
            project::Event::WorktreeUpdatedEntries(_, changes) => {
                changes.iter().any(|(path, _, _)| {
                    matches!(path.as_unix_str(), "Gemfile.lock" | "config/deploy.yml")
                })
            }
            _ => false,
        };
        if changed && window.is_window_active() {
            refresh_project_tools(workspace, window, cx);
        }
    })
    .detach();
}

fn refresh_project_tools(workspace: &Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    if !workspace.project().read(cx).is_local() {
        // A remote project's files aren't read here, so every command shows,
        // rather than the commands of the window active before it.
        if cx.try_global::<ProjectTools>() != Some(&ProjectTools(None)) {
            cx.set_global(ProjectTools(None));
        }
        return;
    }
    let roots: Vec<PathBuf> = workspace
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
        .collect();
    let fs = workspace.app_state().fs.clone();
    cx.spawn_in(window, async move |_, cx| {
        let mut tools = None;
        for root in roots {
            if !fs.is_file(&root.join("bin/rails")).await {
                continue;
            }
            let lockfile = fs
                .load(&root.join("Gemfile.lock"))
                .await
                .unwrap_or_default();
            tools = Some(InstalledTools {
                gems: command_picker::parse_lockfile_specs(&lockfile)
                    .into_iter()
                    .map(|(gem, _)| gem)
                    .collect(),
                kamal_config: fs.is_file(&root.join("config/deploy.yml")).await,
            });
            break;
        }
        let tools = ProjectTools(tools);
        cx.update(|window, cx| {
            // Another window may have become active while this one was read,
            // and its project's tools are the ones the menu shows.
            if window.is_window_active() && cx.try_global::<ProjectTools>() != Some(&tools) {
                cx.set_global(tools);
            }
        })
        .log_err();
    })
    .detach();
}

pub fn init(cx: &mut App) {
    test_tasks::init(cx);
    visual_editor::register(routes_editor::RoutesVisualEditor, cx);
    visual_editor::register(gemfile_editor::GemfileVisualEditor, cx);
    visual_editor::register(database_editor::DatabaseVisualEditor, cx);
    visual_editor::register(config_editor::ConfigVisualEditor, cx);
    visual_editor::register(locale_editor::LocaleVisualEditor, cx);
    visual_editor::register(yaml_file_editor::YamlFileVisualEditor, cx);
    visual_editor::register(puma_editor::PumaVisualEditor, cx);
    visual_editor::register(ruby_calls_editor::RubyCallsVisualEditor, cx);
    visual_editor::register(dockerfile_editor::DockerfileVisualEditor, cx);
    visual_editor::register(ruby_version_editor::RubyVersionVisualEditor, cx);
    visual_editor::register(schema_editor::SchemaVisualEditor, cx);
    visual_editor::register(fixtures_editor::FixturesVisualEditor, cx);
    visual_editor::register(github_editor::GithubVisualEditor, cx);
    visual_editor::register(gemfile_lock_editor::GemfileLockVisualEditor, cx);
    visual_editor::register(credentials_editor::CredentialsVisualEditor, cx);
    visual_editor::register(gitignore_editor::GitignoreVisualEditor, cx);
    visual_editor::register(list_editor::ListVisualEditor, cx);
    visual_editor::register(mise_editor::MiseVisualEditor, cx);
    visual_editor::register(erb_editor::ErbVisualEditor, cx);
    visual_editor::register(jbuilder_editor::JbuilderVisualEditor, cx);
    // Insert Code is registered on each editor, and only while its file has
    // something to insert, so the action is unavailable elsewhere: hidden
    // from the context menu, grayed out in the Edit menu, its key unbound.
    cx.observe_new(|editor: &mut Editor, _window, _cx| {
        let class_cache = Rc::new(RefCell::new(None));
        editor
            .register_action_renderer(move |editor, window, cx| {
                if !command_picker::can_insert_code(editor, &class_cache, cx) {
                    return;
                }
                let Some(workspace) = editor.workspace() else {
                    return;
                };
                let workspace = workspace.downgrade();
                window.on_action(
                    TypeId::of::<zed_actions::rails::InsertCode>(),
                    move |_, phase, window, cx| {
                        if phase == DispatchPhase::Bubble {
                            workspace
                                .update(cx, |workspace, cx| {
                                    command_picker::toggle_insert_code_picker(workspace, window, cx)
                                })
                                .log_err();
                        }
                    },
                );
            })
            .detach();
    })
    .detach();
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        if let Some(window) = window {
            watch_project_tools(workspace, window, cx);
        }
        register_more_rails_actions(workspace);
        register_bundle_actions(workspace);
        register_kamal_actions(workspace);
        register_mise_actions(workspace);
        workspace
            .register_action(
                |workspace, _: &zed_actions::rails::NewProject, window, cx| {
                    new_project::NewProjectDialog::toggle(workspace, window, cx);
                },
            )
            .register_action(|workspace, _: &zed_actions::rails::Generate, window, cx| {
                command_picker::toggle_generate_picker(workspace, window, cx);
            })
            .register_action(
                |workspace, _: &zed_actions::rails::GenerateModel, window, cx| {
                    command_picker::toggle_generator_form(
                        workspace,
                        "model".to_string(),
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::GenerateMigration, window, cx| {
                    command_picker::toggle_generator_form(
                        workspace,
                        "migration".to_string(),
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::GenerateController, window, cx| {
                    command_picker::toggle_generator_form(
                        workspace,
                        "controller".to_string(),
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::GenerateScaffold, window, cx| {
                    command_picker::toggle_generator_form(
                        workspace,
                        "scaffold".to_string(),
                        window,
                        cx,
                    );
                },
            )
            .register_action(|workspace, _: &zed_actions::rails::Server, window, cx| {
                start_server(workspace, window, cx);
            })
            // Each console opens in a new tab, so running one again doesn't
            // end a session that is still in use.
            .register_action(|workspace, _: &zed_actions::rails::Console, window, cx| {
                run_interactive_command(workspace, vec!["console".to_string()], true, window, cx);
            })
            .register_action(
                |workspace, _: &zed_actions::rails::DatabaseConsole, window, cx| {
                    run_interactive_command(
                        workspace,
                        vec!["dbconsole".to_string()],
                        true,
                        window,
                        cx,
                    );
                },
            )
            .register_action(|workspace, _: &zed_actions::rails::RunCode, window, cx| {
                options_dialog::toggle_run_code(workspace, window, cx);
            })
            .register_action(|workspace, _: &zed_actions::rails::RunScript, window, cx| {
                command_picker::toggle_run_script_picker(workspace, window, cx);
            })
            .register_action(|workspace, _: &zed_actions::rails::Boot, window, cx| {
                run_rails_command(workspace, vec!["boot".to_string()], window, cx);
            })
            .register_action(|workspace, _: &zed_actions::rails::Routes, window, cx| {
                toggle_dialog(workspace, window, cx, |workspace, project_root, window, cx| {
                    RoutesDialog::new(workspace, project_root, window, cx)
                });
            })
            .register_action(|workspace, _: &zed_actions::rails::About, window, cx| {
                run_rails_command(workspace, vec!["about".to_string()], window, cx);
            })
            .register_action(
                |workspace, _: &zed_actions::rails::Initializers, window, cx| {
                    run_rails_command(workspace, vec!["initializers".to_string()], window, cx);
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::Middleware, window, cx| {
                    run_rails_command(workspace, vec!["middleware".to_string()], window, cx);
                },
            )
            .register_action(|workspace, _: &zed_actions::rails::Stats, window, cx| {
                run_rails_command(workspace, vec!["stats".to_string()], window, cx);
            })
            .register_action(
                |workspace, _: &zed_actions::rails::AssetsPrecompile, window, cx| {
                    run_rails_command(workspace, vec!["assets:precompile".to_string()], window, cx);
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::AssetsClean, window, cx| {
                    options_dialog::toggle_assets_clean(workspace, window, cx);
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::AssetsClobber, window, cx| {
                    run_rails_command(workspace, vec!["assets:clobber".to_string()], window, cx);
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::AssetsReveal, window, cx| {
                    run_rails_command(workspace, vec!["assets:reveal".to_string()], window, cx);
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::AssetsRevealFull, window, cx| {
                    run_rails_command(
                        workspace,
                        vec!["assets:reveal:full".to_string()],
                        window,
                        cx,
                    );
                },
            )
            .register_action(|workspace, _: &zed_actions::bundle::Install, window, cx| {
                run_bundle_command(workspace, vec!["install".to_string()], window, cx);
            })
            .register_action(|_, _: &zed_actions::bundle::Update, window, cx| {
                after_confirmation(
                    "Update all gems?",
                    "This runs `bundle update`, which updates every gem to the newest version the \
                     Gemfile allows and rewrites Gemfile.lock.",
                    "Update",
                    window,
                    cx,
                    |workspace, window, cx| {
                        run_bundle_command(workspace, vec!["update".to_string()], window, cx)
                    },
                );
            })
            .register_action(|workspace, _: &zed_actions::bundle::Add, window, cx| {
                toggle_dialog(workspace, window, cx, |workspace, _, window, cx| {
                    BundleAddDialog::new(workspace, window, cx)
                });
            })
            .register_action(|workspace, _: &zed_actions::bundle::Open, window, cx| {
                command_picker::toggle_bundle_open_picker(workspace, window, cx);
            })
            .register_action(|workspace, _: &zed_actions::bundle::Remove, window, cx| {
                command_picker::toggle_bundle_remove_picker(workspace, window, cx);
            })
            .register_action(|workspace, _: &zed_actions::bundle::Outdated, window, cx| {
                run_bundle_command(workspace, vec!["outdated".to_string()], window, cx);
            })
            .register_action(|workspace, _: &zed_actions::rails::Notes, window, cx| {
                options_dialog::toggle_notes(workspace, window, cx);
            })
            .register_action(|workspace, _: &zed_actions::rails::TmpClear, window, cx| {
                run_rails_command(workspace, vec!["tmp:clear".to_string()], window, cx);
            })
            .register_action(
                |workspace, _: &zed_actions::rails::TmpCacheClear, window, cx| {
                    run_rails_command(workspace, vec!["tmp:cache:clear".to_string()], window, cx);
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::TmpSocketsClear, window, cx| {
                    run_rails_command(workspace, vec!["tmp:sockets:clear".to_string()], window, cx);
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::TmpScreenshotsClear, window, cx| {
                    run_rails_command(
                        workspace,
                        vec!["tmp:screenshots:clear".to_string()],
                        window,
                        cx,
                    );
                },
            )
            .register_action(|workspace, _: &zed_actions::rails::TmpCreate, window, cx| {
                run_rails_command(workspace, vec!["tmp:create".to_string()], window, cx);
            })
            .register_action(|workspace, _: &zed_actions::rails::Secret, window, cx| {
                run_rails_command(workspace, vec!["secret".to_string()], window, cx);
            })
            .register_action(
                |workspace, _: &zed_actions::rails::CredentialsEdit, window, cx| {
                    options_dialog::toggle_credentials_edit(workspace, window, cx);
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::CredentialsShow, window, cx| {
                    options_dialog::toggle_credentials_show(workspace, window, cx);
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::DatabaseCreate, window, cx| {
                    run_rails_command(workspace, vec!["db:create".to_string()], window, cx);
                },
            )
            .register_action(
                |_workspace, _: &zed_actions::rails::DatabaseDrop, window, cx| {
                    run_rails_command_after_confirmation(
                        vec!["db:drop".to_string()],
                        "Drop the database?",
                        "This runs `bin/rails db:drop`, which deletes the development and test \
                         databases and all of their data.",
                        "Drop Database",
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::DatabaseMigrate, window, cx| {
                    run_rails_command(workspace, vec!["db:migrate".to_string()], window, cx);
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::DatabaseMigrateUp, window, cx| {
                    command_picker::toggle_migration_picker(
                        MigrationDirection::Up,
                        workspace,
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::DatabaseMigrateDown, window, cx| {
                    command_picker::toggle_migration_picker(
                        MigrationDirection::Down,
                        workspace,
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::DatabaseVersion, window, cx| {
                    run_rails_command(workspace, vec!["db:version".to_string()], window, cx);
                },
            )
            .register_action(
                |_workspace, _: &zed_actions::rails::DatabaseFixturesLoad, window, cx| {
                    run_rails_command_after_confirmation(
                        vec!["db:fixtures:load".to_string()],
                        "Load the fixtures?",
                        "This runs `bin/rails db:fixtures:load`, which deletes the existing rows in \
                         every table that has a fixture file before loading the fixtures.",
                        "Load Fixtures",
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::DatabaseSystemChange, window, cx| {
                    with_rails_project_root(workspace, window, cx, |workspace, _, window, cx| {
                        command_picker::toggle_database_system_picker(workspace, window, cx);
                    });
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::DatabaseEncryptionInit, window, cx| {
                    run_rails_command(
                        workspace,
                        vec!["db:encryption:init".to_string()],
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |_workspace, _: &zed_actions::rails::DatabaseRollback, window, cx| {
                    run_rails_command_after_confirmation(
                        vec!["db:rollback".to_string()],
                        "Roll back the last migration?",
                        "This runs `bin/rails db:rollback`, which undoes the last migration, so \
                         the columns or tables it added and their data are lost.",
                        "Roll Back",
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::DatabaseRollbackSteps, window, cx| {
                    command_picker::toggle_rollback_picker(workspace, window, cx);
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::RunAllTests, window, cx| {
                    test_tasks::run_all_tests(workspace, window, cx);
                },
            )
            .register_action(|workspace, _: &zed_actions::rails::TestAll, window, cx| {
                test_tasks::run_tests(workspace, test_tasks::TestScope::AllWithSystem, window, cx);
            })
            .register_action(|workspace, _: &zed_actions::rails::TestSystem, window, cx| {
                test_tasks::run_tests(workspace, test_tasks::TestScope::System, window, cx);
            })
            .register_action(
                |workspace, _: &zed_actions::rails::DatabaseMigrateStatus, window, cx| {
                    run_rails_command(workspace, vec!["db:migrate:status".to_string()], window, cx);
                },
            )
            .register_action(
                |_workspace, _: &zed_actions::rails::DatabaseMigrateRedo, window, cx| {
                    run_rails_command_after_confirmation(
                        vec!["db:migrate:redo".to_string()],
                        "Redo the last migration?",
                        "This runs `bin/rails db:migrate:redo`, which undoes the last migration \
                         and runs it again, so the data in the columns or tables it added is lost.",
                        "Redo",
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::DatabaseSchemaDump, window, cx| {
                    run_rails_command(workspace, vec!["db:schema:dump".to_string()], window, cx);
                },
            )
            .register_action(
                |_workspace, _: &zed_actions::rails::DatabaseSchemaLoad, window, cx| {
                    run_rails_command_after_confirmation(
                        vec!["db:schema:load".to_string()],
                        "Load the schema?",
                        "This runs `bin/rails db:schema:load`, which recreates every table from \
                         db/schema.rb, so all existing data is lost.",
                        "Load Schema",
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |_workspace, _: &zed_actions::rails::DatabaseReset, window, cx| {
                    run_rails_command_after_confirmation(
                        vec!["db:reset".to_string()],
                        "Reset the database?",
                        "This runs `bin/rails db:reset`, which drops the database and sets it up \
                         again from db/schema.rb and the seeds, so all existing data is lost.",
                        "Reset Database",
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |_workspace, _: &zed_actions::rails::DatabaseSeedReplant, window, cx| {
                    run_rails_command_after_confirmation(
                        vec!["db:seed:replant".to_string()],
                        "Replant the seeds?",
                        "This runs `bin/rails db:seed:replant`, which empties every table in the \
                         database and then runs the seeds, so all existing data is lost.",
                        "Replant Seeds",
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |_workspace, _: &zed_actions::rails::DatabaseSetup, window, cx| {
                    run_rails_command_after_confirmation(
                        vec!["db:setup".to_string()],
                        "Set up the database?",
                        "This runs `bin/rails db:setup`, which creates the database, loads \
                         db/schema.rb and runs the seeds. Loading the schema recreates every \
                         table, so data in an existing database is lost.",
                        "Set Up Database",
                        window,
                        cx,
                    );
                },
            )
            .register_action(
                |workspace, _: &zed_actions::rails::DatabaseSeed, window, cx| {
                    run_rails_command(workspace, vec!["db:seed".to_string()], window, cx);
                },
            );
    })
    .detach();
}

/// Opens a dialog for the first open folder that is a Rails
/// application, or explains why it can't.
fn toggle_dialog<V: ModalView>(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    build: impl FnOnce(WeakEntity<Workspace>, PathBuf, &mut Window, &mut Context<V>) -> V + 'static,
) {
    with_rails_project_root(
        workspace,
        window,
        cx,
        move |workspace, project_root, window, cx| {
            let workspace_handle = cx.weak_entity();
            workspace.toggle_modal(window, cx, |window, cx| {
                build(workspace_handle, project_root, window, cx)
            });
        },
    );
}

/// Starts `bin/rails server`. It always runs in the same terminal tab, so
/// running this again restarts the server rather than starting a second one
/// that would fail on the port the first one holds.
fn start_server(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    run_interactive_command(workspace, vec!["server".to_string()], false, window, cx);
}

/// Runs a `bin/rails` command the user works in until they quit it, such as
/// the server or a console, in a terminal tab.
pub(crate) fn run_interactive_command(
    workspace: &mut Workspace,
    arguments: Vec<String>,
    use_new_terminal: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    with_rails_project_root(
        workspace,
        window,
        cx,
        move |workspace, project_root, window, cx| {
            let subcommand = arguments.join(" ");
            let command = match spawn_command(
                workspace,
                "bin/rails",
                &arguments,
                project_root,
                format!("rails {subcommand}"),
                use_new_terminal,
                window,
                cx,
            ) {
                Ok(command) => command,
                Err(error) => {
                    workspace.show_error(format!("{error:#}"), cx);
                    return;
                }
            };
            // Quitting with Ctrl-C or Ctrl-D can exit with a failure status, so
            // only a failure to start the command at all is worth reporting.
            cx.spawn(async move |_, _| {
                if let Some(Err(error)) = command.await {
                    log::error!("Failed to run `rails {subcommand}`: {error:#}");
                }
            })
            .detach();
        },
    );
}

/// Runs a `bin/rails` command that deletes data, once the user confirms,
/// since it can't be undone.
pub(crate) fn run_rails_command_after_confirmation(
    arguments: Vec<String>,
    message: &str,
    detail: &str,
    confirm_label: &str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    after_confirmation(
        message,
        detail,
        confirm_label,
        window,
        cx,
        move |workspace, window, cx| run_rails_command(workspace, arguments, window, cx),
    );
}

/// Asks the user to confirm with a warning prompt, then runs `then`.
fn after_confirmation(
    message: &str,
    detail: &str,
    confirm_label: &str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    then: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
) {
    let answer = window.prompt(
        PromptLevel::Warning,
        message,
        Some(detail),
        &[confirm_label, "Cancel"],
        cx,
    );
    cx.spawn_in(window, async move |workspace, cx| {
        if answer.await.log_err() != Some(0) {
            return;
        }
        workspace
            .update_in(cx, |workspace, window, cx| then(workspace, window, cx))
            .log_err();
    })
    .detach();
}

/// Runs a one-off `bin/rails` command, such as `db:create`, in a new terminal
/// tab and reports a failure as an error.
fn run_rails_command(
    workspace: &mut Workspace,
    arguments: Vec<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    run_project_command(workspace, "bin/rails", "rails", arguments, window, cx);
}

fn register_more_rails_actions(workspace: &mut Workspace) {
    fn run(
        arguments: &'static [&'static str],
    ) -> impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) {
        move |workspace, window, cx| {
            let arguments = arguments
                .iter()
                .map(|argument| argument.to_string())
                .collect();
            run_rails_command(workspace, arguments, window, cx);
        }
    }

    macro_rules! register {
        ($action:ident, $handler:expr) => {{
            let handler = $handler;
            workspace.register_action(
                move |workspace, _: &zed_actions::rails::$action, window, cx| {
                    handler(workspace, window, cx)
                },
            );
        }};
    }

    register!(Destroy, command_picker::toggle_destroy_dialog);
    register!(TestDatabase, run(&["test:db"]));
    register!(TestWithOptions, options_dialog::toggle_tests);
    register!(DatabasePrepare, run(&["db:prepare"]));
    register!(
        DatabaseMigrateReset,
        |_: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>| {
            run_rails_command_after_confirmation(
                vec!["db:migrate:reset".to_string()],
                "Reset the database from its migrations?",
                "This runs `bin/rails db:migrate:reset`, which drops the database, deletes all of its \
                 data, and recreates it by running every migration.",
                "Reset Database",
                window,
                cx,
            )
        }
    );
    register!(DatabaseSchemaCacheDump, run(&["db:schema:cache:dump"]));
    register!(DatabaseSchemaCacheClear, run(&["db:schema:cache:clear"]));
    register!(DatabaseEnvironmentSet, run(&["db:environment:set"]));
    register!(CredentialsFetch, options_dialog::toggle_credentials_fetch);
    register!(
        CredentialsDiffEnroll,
        run(&["credentials:diff", "--enroll"])
    );
    register!(
        CredentialsDiffDisenroll,
        run(&["credentials:diff", "--disenroll"])
    );
    register!(
        EncryptedEdit,
        |workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>| {
            command_picker::toggle_encrypted_file_picker(workspace, true, window, cx)
        }
    );
    register!(
        EncryptedShow,
        |workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>| {
            command_picker::toggle_encrypted_file_picker(workspace, false, window, cx)
        }
    );
    register!(LogClear, run(&["log:clear"]));
    register!(Restart, run(&["restart"]));
    register!(Version, run(&["version"]));
    register!(ZeitwerkCheck, run(&["zeitwerk:check"]));
    register!(TimeZones, options_dialog::toggle_time_zones);
    register!(DevCache, run(&["dev:cache"]));
    register!(InstallActionText, run(&["action_text:install"]));
    register!(InstallActiveStorage, run(&["active_storage:install"]));
    register!(InstallActionMailbox, run(&["action_mailbox:install"]));
    register!(InstallSolidQueue, run(&["solid_queue:install"]));
    register!(InstallSolidCache, run(&["solid_cache:install"]));
    register!(InstallSolidCable, run(&["solid_cable:install"]));
    register!(InstallTurbo, run(&["turbo:install"]));
    register!(InstallStimulus, run(&["stimulus:install"]));
    register!(InstallImportmap, run(&["importmap:install"]));
    register!(InstallDevcontainer, run(&["devcontainer"]));

    fn interactive(
        arguments: &'static [&'static str],
        new_terminal: bool,
    ) -> impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) {
        move |workspace, window, cx| {
            let arguments = arguments
                .iter()
                .map(|argument| argument.to_string())
                .collect();
            run_interactive_command(workspace, arguments, new_terminal, window, cx);
        }
    }

    register!(ServerWithOptions, options_dialog::toggle_server);
    // Each console opens in a new tab, so a session in use keeps going.
    register!(ConsoleSandbox, interactive(&["console", "--sandbox"], true));
    register!(
        DatabaseConsoleWithPassword,
        interactive(&["dbconsole", "--include-password"], true)
    );
    register!(LogClearSelected, command_picker::toggle_log_file_picker);
    register!(InstallTurboImportmap, run(&["turbo:install:importmap"]));
    register!(InstallTurboBun, run(&["turbo:install:bun"]));
    register!(InstallTurboNode, run(&["turbo:install:node"]));
    register!(
        InstallStimulusImportmap,
        run(&["stimulus:install:importmap"])
    );
    register!(InstallStimulusBun, run(&["stimulus:install:bun"]));
    register!(InstallStimulusNode, run(&["stimulus:install:node"]));
    register!(
        InstallActionTextMigrations,
        run(&["action_text:install:migrations"])
    );
    register!(
        InstallActionMailboxMigrations,
        run(&["action_mailbox:install:migrations"])
    );
    // `app:update` asks before overwriting each changed file, so it needs a
    // terminal the user can answer in.
    register!(AppUpdate, interactive(&["app:update"], true));
    register!(AppTemplate, command_picker::toggle_app_template_picker);
    register!(PluginNew, options_dialog::toggle_plugin_new);
    register!(SolidQueueStart, interactive(&["solid_queue:start"], true));
    register!(SolidQueueCheck, run(&["solid_queue:check"]));
    register!(SolidQueueUpdate, run(&["solid_queue:update"]));
    register!(StimulusManifestDisplay, run(&["stimulus:manifest:display"]));
    register!(StimulusManifestUpdate, run(&["stimulus:manifest:update"]));
    register!(YarnInstall, run(&["yarn:install"]));
    register!(JavascriptBuild, run(&["javascript:build"]));
    register!(JavascriptClobber, run(&["javascript:clobber"]));
    register!(JavascriptInstall, run(&["javascript:install"]));
    register!(InstallJavascriptBun, run(&["javascript:install:bun"]));
    register!(
        InstallJavascriptEsbuild,
        run(&["javascript:install:esbuild"])
    );
    register!(InstallJavascriptRollup, run(&["javascript:install:rollup"]));
    register!(
        InstallJavascriptWebpack,
        run(&["javascript:install:webpack"])
    );
    register!(CssBuild, run(&["css:build"]));
    register!(CssClobber, run(&["css:clobber"]));
    register!(CssInstall, run(&["css:install"]));
    register!(InstallCssTailwind, run(&["css:install:tailwind"]));
    register!(InstallCssBootstrap, run(&["css:install:bootstrap"]));
    register!(InstallCssBulma, run(&["css:install:bulma"]));
    register!(InstallCssPostcss, run(&["css:install:postcss"]));
    register!(InstallCssSass, run(&["css:install:sass"]));
    register!(TailwindBuild, run(&["tailwindcss:build"]));
    // The watchers run until they are stopped, and a second one would only
    // repeat the first one's builds, so each keeps to a single terminal tab.
    register!(TailwindWatch, interactive(&["tailwindcss:watch"], false));
    register!(TailwindClobber, run(&["tailwindcss:clobber"]));
    register!(TailwindEngines, run(&["tailwindcss:engines"]));
    register!(TailwindUpgrade, run(&["tailwindcss:upgrade"]));
    register!(InstallTailwind, run(&["tailwindcss:install"]));
    register!(DartSassBuild, run(&["dartsass:build"]));
    register!(DartSassWatch, interactive(&["dartsass:watch"], false));
    register!(DartSassClobber, run(&["dartsass:clobber"]));
    register!(InstallDartSass, run(&["dartsass:install"]));
    register!(
        CacheDigestsDependencies,
        options_dialog::toggle_template_dependencies
    );
}

fn register_bundle_actions(workspace: &mut Workspace) {
    fn run(
        arguments: &'static [&'static str],
    ) -> impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) {
        move |workspace, window, cx| {
            let arguments = arguments
                .iter()
                .map(|argument| argument.to_string())
                .collect();
            run_bundle_command(workspace, arguments, window, cx);
        }
    }

    fn run_after_confirmation(
        arguments: &'static [&'static str],
        message: &'static str,
        detail: &'static str,
        label: &'static str,
    ) -> impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) {
        move |_, window, cx| {
            after_confirmation(
                message,
                detail,
                label,
                window,
                cx,
                move |workspace, window, cx| {
                    let arguments = arguments
                        .iter()
                        .map(|argument| argument.to_string())
                        .collect();
                    run_bundle_command(workspace, arguments, window, cx)
                },
            );
        }
    }

    fn type_input(
        input: command_picker::BundleInput,
    ) -> impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) {
        move |workspace, window, cx| {
            command_picker::toggle_bundle_input_picker(workspace, input, window, cx);
        }
    }

    macro_rules! register {
        ($action:ident, $handler:expr) => {{
            let handler = $handler;
            workspace.register_action(
                move |workspace, _: &zed_actions::bundle::$action, window, cx| {
                    handler(workspace, window, cx)
                },
            );
        }};
    }

    use command_picker::BundleInput;
    register!(OutdatedWithOptions, options_dialog::toggle_bundle_outdated);
    register!(UpdateWithOptions, options_dialog::toggle_bundle_update);
    register!(InstallWithOptions, options_dialog::toggle_bundle_install);
    register!(Check, run(&["check"]));
    register!(List, run(&["list"]));
    register!(Info, command_picker::toggle_bundle_info_picker);
    register!(Show, command_picker::toggle_bundle_show_picker);
    register!(Licenses, run(&["licenses"]));
    register!(Fund, run(&["fund"]));
    register!(Platform, run(&["platform"]));
    register!(Exec, command_picker::toggle_bundle_exec_picker);
    register!(Binstubs, command_picker::toggle_bundle_binstubs_picker);
    register!(Cache, run(&["cache"]));
    register!(Lock, run(&["lock"]));
    register!(
        LockAddPlatform,
        |workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>| {
            command_picker::toggle_bundle_lock_platform_picker(workspace, true, window, cx)
        }
    );
    register!(
        LockRemovePlatform,
        |workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>| {
            command_picker::toggle_bundle_lock_platform_picker(workspace, false, window, cx)
        }
    );
    register!(ConfigList, run(&["config", "list"]));
    register!(ConfigSet, options_dialog::toggle_bundle_config_set);
    register!(
        ConfigUnset,
        command_picker::toggle_bundle_config_unset_picker
    );
    register!(
        Clean,
        run_after_confirmation(
            &["clean"],
            "Remove unused gems?",
            "This runs `bundle clean`, which deletes every installed gem the bundle doesn't use. It only works \
             when the gems are installed to a project path.",
            "Clean",
        )
    );
    register!(Doctor, run(&["doctor"]));
    register!(Env, run(&["env"]));
    register!(Issue, run(&["issue"]));
    register!(PluginList, run(&["plugin", "list"]));
    register!(PluginInstall, type_input(BundleInput::PluginInstall));
    register!(
        PluginUninstall,
        command_picker::toggle_bundle_plugin_uninstall_picker
    );
    register!(Version, run(&["version"]));
    register!(Help, command_picker::toggle_bundle_help_picker);
}

fn register_mise_actions(workspace: &mut Workspace) {
    fn run(
        arguments: &'static [&'static str],
    ) -> impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) {
        move |workspace, window, cx| {
            let arguments = arguments
                .iter()
                .map(|argument| argument.to_string())
                .collect();
            run_mise_command(workspace, arguments, window, cx);
        }
    }

    fn run_after_confirmation(
        arguments: &'static [&'static str],
        message: &'static str,
        detail: &'static str,
        label: &'static str,
    ) -> impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) {
        move |_, window, cx| {
            after_confirmation(
                message,
                detail,
                label,
                window,
                cx,
                move |workspace, window, cx| {
                    let arguments = arguments
                        .iter()
                        .map(|argument| argument.to_string())
                        .collect();
                    run_mise_command(workspace, arguments, window, cx)
                },
            );
        }
    }

    macro_rules! register {
        ($action:ident, $handler:expr) => {{
            let handler = $handler;
            workspace.register_action(
                move |workspace, _: &zed_actions::mise::$action, window, cx| {
                    handler(workspace, window, cx)
                },
            );
        }};
    }

    fn pick(
        pick: command_picker::MisePick,
    ) -> impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) {
        move |workspace, window, cx| command_picker::toggle_mise_picker(workspace, pick, window, cx)
    }

    use command_picker::MisePick;
    register!(Install, run(&["install"]));
    register!(InstallTool, pick(MisePick::Install));
    register!(Use, pick(MisePick::Use));
    register!(Unuse, pick(MisePick::Unuse));
    register!(Outdated, run(&["outdated"]));
    register!(UpgradeTool, pick(MisePick::Upgrade));
    register!(
        UpgradeBump,
        run_after_confirmation(
            &["upgrade", "--bump"],
            "Upgrade the project's tools to their latest versions?",
            "mise upgrade --bump installs the newest version of each tool, even past what its \
             config allows, and writes that version to the config.",
            "Upgrade",
        )
    );
    register!(WatchTask, pick(MisePick::WatchTask));
    register!(Exec, pick(MisePick::Exec));
    register!(Versions, pick(MisePick::Versions));
    register!(Latest, pick(MisePick::Latest));
    register!(ToolInfo, pick(MisePick::ToolInfo));
    register!(Where, pick(MisePick::Where));
    register!(Which, pick(MisePick::Which));
    register!(Uninstall, pick(MisePick::Uninstall));
    register!(Search, pick(MisePick::Search));
    register!(Registry, run(&["registry"]));
    register!(Untrust, run(&["trust", "--untrust"]));
    register!(Variables, run(&["set"]));
    register!(SetVariable, pick(MisePick::SetVariable));
    register!(UnsetVariable, pick(MisePick::UnsetVariable));
    register!(ConfigFiles, run(&["config", "ls"]));
    register!(Format, run(&["fmt"]));
    register!(Settings, run(&["settings"]));
    register!(SetSetting, pick(MisePick::SetSetting));
    register!(Aliases, run(&["alias", "ls"]));
    register!(Plugins, run(&["plugins", "ls"]));
    register!(PluginInstall, pick(MisePick::PluginInstall));
    register!(PluginUpdate, run(&["plugins", "update"]));
    register!(PluginUninstall, pick(MisePick::PluginUninstall));
    register!(Backends, run(&["backends", "ls"]));
    register!(Reshim, run(&["reshim"]));
    register!(ClearCache, run(&["cache", "clear"]));
    register!(Lock, run(&["lock"]));
    register!(BinPaths, run(&["bin-paths"]));
    register!(
        SelfUpdate,
        run_after_confirmation(
            &["self-update", "--yes"],
            "Update mise?",
            "mise self-update downloads the newest mise and replaces this one. It doesn't work \
             when mise was installed with a package manager, such as Homebrew.",
            "Update",
        )
    );
    register!(
        Upgrade,
        run_after_confirmation(
            &["upgrade"],
            "Upgrade the project's tools?",
            "mise upgrade installs the newest version each tool's config allows and uses it \
             from now on.",
            "Upgrade",
        )
    );
    register!(List, run(&["ls", "--current"]));
    register!(RunTask, pick(MisePick::RunTask));
    register!(Tasks, run(&["tasks", "ls"]));
    register!(Trust, run(&["trust"]));
    register!(Env, run(&["env"]));
    register!(Doctor, run(&["doctor"]));
    register!(
        Prune,
        run_after_confirmation(
            &["prune"],
            "Remove unused tool versions?",
            "mise prune deletes every installed tool version that no mise config uses, \
             for every project on this computer.",
            "Prune",
        )
    );
    register!(Version, run(&["version"]));
}

fn register_kamal_actions(workspace: &mut Workspace) {
    fn owned(arguments: &[&str]) -> Vec<String> {
        arguments
            .iter()
            .map(|argument| argument.to_string())
            .collect()
    }

    fn run(
        arguments: &'static [&'static str],
    ) -> impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) {
        move |workspace, window, cx| {
            run_kamal_command(workspace, owned(arguments), window, cx);
        }
    }

    fn pick_accessory(
        command: AccessoryCommand,
    ) -> impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) {
        move |workspace, window, cx| {
            command_picker::toggle_kamal_accessory_picker(workspace, command, window, cx);
        }
    }

    fn run_after_confirmation(
        arguments: &'static [&'static str],
        message: &'static str,
        detail: &'static str,
        confirm_label: &'static str,
    ) -> impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) {
        // These reach real servers, so the question names the destination and
        // hosts the target points at before anything runs.
        let on_servers = !matches!(arguments.first(), Some(&("config" | "secrets" | "build")));
        move |workspace, window, cx| {
            with_rails_project_root(
                workspace,
                window,
                cx,
                move |workspace, project_root, window, cx| {
                    let target = kamal::kamal_target(&project_root, cx);
                    let fs = workspace.app_state().fs.clone();
                    cx.spawn_in(window, async move |workspace, cx| {
                        let hosts = if on_servers {
                            kamal::target_hosts(fs.as_ref(), &project_root, &target).await
                        } else {
                            Vec::new()
                        };
                        let message =
                            kamal::confirmation_message(message, &target, &hosts, on_servers);
                        workspace
                            .update_in(cx, |_, window, cx| {
                                after_confirmation(
                                    &message,
                                    detail,
                                    confirm_label,
                                    window,
                                    cx,
                                    |workspace, window, cx| {
                                        run_kamal_command(workspace, owned(arguments), window, cx)
                                    },
                                );
                            })
                            .log_err();
                    })
                    .detach();
                },
            );
        }
    }

    macro_rules! register {
        ($action:ident, $handler:expr) => {{
            let handler = $handler;
            workspace.register_action(
                move |workspace, _: &zed_actions::kamal::$action, window, cx| {
                    handler(workspace, window, cx)
                },
            );
        }};
    }

    register!(
        Setup,
        run_after_confirmation(
            &["setup"],
            "Set up the servers?",
            "This runs `bin/kamal setup`, which installs Docker on the servers, boots the accessories and deploys the app.",
            "Set Up",
        )
    );
    register!(Deploy, run(&["deploy"]));
    register!(Redeploy, run(&["redeploy"]));
    register!(
        Console,
        run(&[
            "app",
            "exec",
            "--interactive",
            "--reuse",
            "bin/rails console"
        ])
    );
    register!(
        DatabaseConsole,
        run(&[
            "app",
            "exec",
            "--interactive",
            "--reuse",
            "bin/rails dbconsole --include-password",
        ])
    );
    register!(
        Shell,
        run(&["app", "exec", "--interactive", "--reuse", "bash"])
    );
    register!(Logs, run(&["app", "logs", "-f"]));
    register!(LogsWithOptions, options_dialog::toggle_kamal_logs);
    register!(Details, run(&["details"]));
    register!(Containers, run(&["app", "containers"]));
    register!(Version, run(&["app", "version"]));
    register!(Audit, run(&["audit"]));
    register!(LockStatus, run(&["lock", "status"]));
    register!(
        Config,
        run_after_confirmation(
            &["config"],
            "Show the configuration?",
            "This runs `bin/kamal config`, which prints the combined configuration, secrets included, in the terminal.",
            "Show",
        )
    );
    register!(AppBoot, run(&["app", "boot"]));
    register!(AppStart, run(&["app", "start"]));
    register!(
        AppStop,
        run_after_confirmation(
            &["app", "stop"],
            "Stop the app?",
            "This runs `bin/kamal app stop`, which stops the app container on the servers, so the app stops serving requests.",
            "Stop",
        )
    );
    register!(
        Maintenance,
        run_after_confirmation(
            &["app", "maintenance"],
            "Put the app in maintenance mode?",
            "This runs `bin/kamal app maintenance`, which shows a maintenance page instead of the app until Live Mode is run.",
            "Maintenance Mode",
        )
    );
    register!(Live, run(&["app", "live"]));
    register!(
        LockRelease,
        run_after_confirmation(
            &["lock", "release"],
            "Release the deploy lock?",
            "This runs `bin/kamal lock release`. Release it only when no deploy is running; another deploy could start while one is in progress.",
            "Release",
        )
    );
    register!(Prune, run(&["prune", "all"]));
    register!(RegistryLogin, run(&["registry", "login"]));
    register!(
        Remove,
        run_after_confirmation(
            &["remove"],
            "Remove the app from the servers?",
            "This runs `bin/kamal remove`, which removes the proxy, app, accessories and their data from the servers.",
            "Remove",
        )
    );
    register!(
        Rollback,
        |workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>| {
            command_picker::toggle_kamal_rollback_picker(workspace, window, cx)
        }
    );
    register!(AccessoryBoot, pick_accessory(AccessoryCommand::Boot));
    register!(AccessoryReboot, pick_accessory(AccessoryCommand::Reboot));
    register!(AccessoryRestart, pick_accessory(AccessoryCommand::Restart));
    register!(AccessoryStart, pick_accessory(AccessoryCommand::Start));
    register!(AccessoryStop, pick_accessory(AccessoryCommand::Stop));
    register!(AccessoryDetails, pick_accessory(AccessoryCommand::Details));
    register!(AccessoryLogs, pick_accessory(AccessoryCommand::Logs));
    register!(AccessoryRemove, pick_accessory(AccessoryCommand::Remove));
    register!(AccessoryExec, pick_accessory(AccessoryCommand::Exec));
    register!(Exec, |workspace: &mut Workspace,
                     window: &mut Window,
                     cx: &mut Context<Workspace>| {
        options_dialog::toggle_kamal_exec(workspace, None, window, cx)
    });
    register!(Target, |workspace: &mut Workspace,
                       window: &mut Window,
                       cx: &mut Context<Workspace>| {
        kamal::KamalTargetDialog::toggle(workspace, window, cx)
    });
    fn type_input(
        input: KamalInput,
    ) -> impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) {
        move |workspace, window, cx| {
            command_picker::toggle_kamal_input_picker(workspace, input, window, cx);
        }
    }

    register!(Init, run(&["init"]));
    register!(ServerBootstrap, run(&["server", "bootstrap"]));
    register!(ServerExec, type_input(KamalInput::ServerExec));
    register!(AppImages, run(&["app", "images"]));
    register!(AppStaleContainers, run(&["app", "stale_containers"]));
    register!(
        AppStopStaleContainers,
        run_after_confirmation(
            &["app", "stale_containers", "--stop"],
            "Stop the stale containers?",
            "This runs `bin/kamal app stale_containers --stop`, which stops app containers left running beside the current one.",
            "Stop",
        )
    );
    register!(
        AppRemove,
        run_after_confirmation(
            &["app", "remove"],
            "Remove the app from the servers?",
            "This runs `bin/kamal app remove`, which removes the app's containers and images from the servers; the accessories and proxy stay.",
            "Remove",
        )
    );
    register!(PruneImages, run(&["prune", "images"]));
    register!(PruneContainers, run(&["prune", "containers"]));
    register!(LockAcquire, type_input(KamalInput::LockMessage));
    register!(RegistryLogout, run(&["registry", "logout"]));
    register!(RegistrySetup, run(&["registry", "setup"]));
    register!(
        RegistryRemove,
        run_after_confirmation(
            &["registry", "remove"],
            "Remove the registry?",
            "This runs `bin/kamal registry remove`, which removes a local registry, or logs out of a remote one, locally and on the servers.",
            "Remove",
        )
    );
    register!(SecretsFetch, options_dialog::toggle_kamal_secrets_fetch);
    register!(SecretsExtract, options_dialog::toggle_kamal_secrets_extract);
    register!(
        SecretsPrint,
        run_after_confirmation(
            &["secrets", "print"],
            "Print the secrets?",
            "This runs `bin/kamal secrets print`, which shows every secret's value in the terminal.",
            "Print",
        )
    );
    register!(Docs, |workspace: &mut Workspace,
                     window: &mut Window,
                     cx: &mut Context<Workspace>| {
        command_picker::toggle_kamal_docs_picker(workspace, window, cx)
    });
    register!(KamalVersion, run(&["version"]));
    register!(BuildPush, run(&["build", "push"]));
    register!(BuildPull, run(&["build", "pull"]));
    register!(BuildDeliver, run(&["build", "deliver"]));
    register!(BuildDev, run(&["build", "dev"]));
    register!(BuildDetails, run(&["build", "details"]));
    register!(BuildCreate, run(&["build", "create"]));
    register!(
        BuildRemove,
        run_after_confirmation(
            &["build", "remove"],
            "Remove the build setup?",
            "This runs `bin/kamal build remove`, which removes the Docker builder Kamal created; the next build creates it again.",
            "Remove",
        )
    );
    register!(ProxyBoot, run(&["proxy", "boot"]));
    register!(ProxyReboot, run(&["proxy", "reboot"]));
    register!(ProxyRestart, run(&["proxy", "restart"]));
    register!(ProxyStart, run(&["proxy", "start"]));
    register!(
        ProxyStop,
        run_after_confirmation(
            &["proxy", "stop"],
            "Stop the proxy?",
            "This runs `bin/kamal proxy stop`, which stops kamal-proxy on the servers, so the app stops receiving requests.",
            "Stop",
        )
    );
    register!(ProxyDetails, run(&["proxy", "details"]));
    register!(ProxyLogs, run(&["proxy", "logs", "-f"]));
    register!(
        ProxyRemove,
        run_after_confirmation(
            &["proxy", "remove"],
            "Remove the proxy?",
            "This runs `bin/kamal proxy remove`, which removes the kamal-proxy container and image from the servers, so the app stops receiving requests.",
            "Remove",
        )
    );
}

/// Runs a `kamal` command, such as `deploy`, with the Rails project's
/// `bin/kamal` in a new terminal tab, on the project's chosen Kamal target.
fn run_kamal_command(
    workspace: &mut Workspace,
    mut arguments: Vec<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    with_rails_project_root(
        workspace,
        window,
        cx,
        move |workspace, project_root, window, cx| {
            arguments.extend(kamal::kamal_target(&project_root, cx).arguments());
            if runs_until_stopped(&arguments) {
                spawn_until_stopped(
                    workspace,
                    "bin/kamal",
                    "kamal",
                    arguments,
                    project_root,
                    window,
                    cx,
                );
            } else {
                spawn_project_command(
                    workspace,
                    "bin/kamal",
                    "kamal",
                    arguments,
                    project_root,
                    window,
                    cx,
                );
            }
        },
    );
}

/// Whether a `kamal` command keeps going until it is stopped: following logs,
/// or a console or shell on the servers.
fn runs_until_stopped(arguments: &[String]) -> bool {
    arguments.iter().any(|argument| {
        matches!(
            argument.as_str(),
            "-f" | "--follow" | "-i" | "--interactive"
        )
    })
}

/// Spawns a command that runs until the user stops it, so the exit status of
/// Ctrl-C or a closed session isn't reported as a failure; only a command that
/// can't start is.
fn spawn_until_stopped(
    workspace: &mut Workspace,
    program: &'static str,
    display_name: &'static str,
    arguments: Vec<String>,
    project_root: PathBuf,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let label = command_preview(display_name, &arguments);
    let command = match spawn_command(
        workspace,
        program,
        &arguments,
        project_root,
        label.clone(),
        true,
        window,
        cx,
    ) {
        Ok(command) => command,
        Err(error) => {
            workspace.show_error(format!("{error:#}"), cx);
            return;
        }
    };
    cx.spawn(async move |_, _| {
        if let Some(Err(error)) = command.await {
            log::error!("Failed to run `{label}`: {error:#}");
        }
    })
    .detach();
}

/// Runs a `bundle` command, such as `install`, in the Rails project's
/// directory in a new terminal tab and reports a failure as an error.
fn run_bundle_command(
    workspace: &mut Workspace,
    arguments: Vec<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    run_project_command(workspace, "bundle", "bundle", arguments, window, cx);
}

/// Runs a `mise` command, such as `install`, in the Rails project's directory
/// in a new terminal tab and reports a failure as an error.
fn run_mise_command(
    workspace: &mut Workspace,
    arguments: Vec<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    run_project_command(workspace, "mise", "mise", arguments, window, cx);
}

/// Runs `program` in the Rails project's directory in a new terminal tab,
/// labelled with `display_name` and the arguments.
pub(crate) fn run_project_command(
    workspace: &mut Workspace,
    program: &'static str,
    display_name: &'static str,
    arguments: Vec<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    with_rails_project_root(
        workspace,
        window,
        cx,
        move |workspace, project_root, window, cx| {
            spawn_project_command(
                workspace,
                program,
                display_name,
                arguments,
                project_root,
                window,
                cx,
            );
        },
    );
}

fn spawn_project_command(
    workspace: &mut Workspace,
    program: &'static str,
    display_name: &'static str,
    arguments: Vec<String>,
    project_root: PathBuf,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let label = command_preview(display_name, &arguments);
    let command = match spawn_command(
        workspace,
        program,
        &arguments,
        project_root,
        label.clone(),
        true,
        window,
        cx,
    ) {
        Ok(command) => command,
        Err(error) => {
            workspace.show_error(format!("{error:#}"), cx);
            return;
        }
    };
    cx.spawn(async move |workspace, cx| {
        if let Err(error) = command_outcome(&label, command.await) {
            workspace
                .update(cx, |workspace, cx| {
                    workspace.show_error(format!("{error:#}"), cx)
                })
                .log_err();
        }
    })
    .detach();
}

/// Runs `then` with the first visible worktree that is a Rails app (has a
/// `bin/rails` file), or tells the user that no Rails project is open.
fn with_rails_project_root(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    then: impl FnOnce(&mut Workspace, PathBuf, &mut Window, &mut Context<Workspace>) + 'static,
) {
    if !workspace.project().read(cx).is_local() {
        workspace.show_error(
            "Rails commands can only run in a local project.".to_string(),
            cx,
        );
        return;
    }
    let roots: Vec<PathBuf> = workspace
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
        .collect();
    let fs = workspace.app_state().fs.clone();

    cx.spawn_in(window, async move |workspace, cx| {
        let mut project_root = None;
        for root in roots {
            if let Ok(Some(metadata)) = fs.metadata(&root.join("bin/rails")).await
                && !metadata.is_dir
            {
                project_root = Some(root);
                break;
            }
        }
        workspace
            .update_in(cx, |workspace, window, cx| match project_root {
                Some(project_root) => then(workspace, project_root, window, cx),
                None => workspace.show_error(
                    "Open a Rails project (a folder with bin/rails) to run Rails commands."
                        .to_string(),
                    cx,
                ),
            })
            .log_err();
    })
    .detach();
}

fn parse_extra_arguments(text: &str) -> Result<Vec<String>, &'static str> {
    shlex::split(text).ok_or("The additional arguments have unbalanced quotes.")
}

fn quote_arguments(arguments: &[String]) -> Result<Vec<String>> {
    arguments
        .iter()
        .map(|argument| {
            shlex::try_quote(argument)
                .map(|quoted| quoted.into_owned())
                .map_err(|error| anyhow!("cannot quote argument {argument:?}: {error}"))
        })
        .collect()
}

fn command_preview(program: &str, arguments: &[String]) -> String {
    let quoted = quote_arguments(arguments).unwrap_or_else(|_| arguments.to_vec());
    format!("{program} {}", quoted.join(" "))
}

/// Runs a Rails command in a new terminal tab, so its output stays visible,
/// and resolves once the command has exited successfully.
pub(crate) fn run_in_terminal(
    workspace: &WeakEntity<Workspace>,
    program: &str,
    arguments: &[String],
    cwd: PathBuf,
    label: String,
    window: &mut Window,
    cx: &mut App,
) -> Result<impl Future<Output = Result<()>> + 'static> {
    let spawn_task = workspace.update(cx, |workspace, cx| {
        spawn_command(
            workspace,
            program,
            arguments,
            cwd,
            label.clone(),
            true,
            window,
            cx,
        )
    })??;

    Ok(async move { command_outcome(&label, spawn_task.await) })
}

fn command_outcome(label: &str, outcome: Option<Result<ExitStatus>>) -> Result<()> {
    match outcome {
        Some(Ok(status)) if status.success() => Ok(()),
        Some(Ok(status)) => Err(anyhow!("`{label}` failed ({status}).")),
        Some(Err(error)) => Err(error.context(format!("Failed to run `{label}`"))),
        None => Err(anyhow!(
            "`{label}` did not finish. Check the terminal for details."
        )),
    }
}

/// Spawns `program` in a terminal tab. With `use_new_terminal` unset, running
/// the same command again replaces the tab it last ran in.
fn spawn_command(
    workspace: &mut Workspace,
    program: &str,
    arguments: &[String],
    cwd: PathBuf,
    label: String,
    use_new_terminal: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Result<Task<Option<Result<ExitStatus>>>> {
    let quoted_arguments = quote_arguments(arguments)?;
    let command_label = command_preview(program, arguments);
    let terminal_key = terminal_key(program, arguments, &command_label);
    let cwd = Some(cwd);
    let shell = workspace
        .project()
        .read(cx)
        .terminal_settings(&cwd, cx)
        .shell
        .clone();
    let spawn_in_terminal = SpawnInTerminal {
        id: TaskId(format!("rails: {terminal_key}")),
        full_label: terminal_key,
        label,
        command: Some(program.to_string()),
        args: quoted_arguments,
        command_label,
        cwd,
        env: command_environment(program, arguments)
            .into_iter()
            .collect(),
        use_new_terminal,
        allow_concurrent_runs: true,
        reveal: RevealStrategy::Always,
        reveal_target: RevealTarget::Dock,
        hide: HideStrategy::Never,
        shell,
        show_summary: true,
        show_command: true,
        show_rerun: false,
        save: SaveStrategy::None,
    };
    Ok(workspace.spawn_in_terminal(spawn_in_terminal, window, cx))
}

/// The environment a command runs with: `credentials:edit` and
/// `encrypted:edit` get an `EDITOR` that opens the decrypted file in a tab of
/// this Zed, instead of whatever editor the terminal has.
fn command_environment(program: &str, arguments: &[String]) -> Vec<(String, String)> {
    if program == "bin/rails"
        && arguments
            .first()
            .is_some_and(|subcommand| subcommand.ends_with(":edit"))
    {
        vec![("EDITOR".to_string(), zed_editor_command())]
    } else {
        Vec::new()
    }
}

/// A command that opens a file in this Zed and waits until its tab is
/// closed: the `cli` beside this Zed's executable when there is one, which
/// works without the `zed` command installed, or else `zed`.
fn zed_editor_command() -> String {
    let fallback = "zed --wait".to_string();
    let Ok(executable) = std::env::current_exe() else {
        return fallback;
    };
    let Some(cli) = executable.parent().map(|directory| directory.join("cli")) else {
        return fallback;
    };
    if !cli.is_file() {
        return fallback;
    }
    // Inside an app bundle, the CLI opens the bundle; in a build folder, the
    // executable itself.
    let app = executable
        .ancestors()
        .find(|path| path.extension().is_some_and(|extension| extension == "app"))
        .unwrap_or(&executable);
    let quote = |path: &std::path::Path| {
        let text = path.to_string_lossy().into_owned();
        shlex::try_quote(&text)
            .map(|quoted| quoted.into_owned())
            .unwrap_or(text)
    };
    format!("{} --zed {} --wait", quote(&cli), quote(app))
}

/// What the terminal panel matches to reuse a command's tab: the command
/// line, except that every `bin/rails server` shares one, whatever its
/// options, so starting the server again replaces the running one instead of
/// failing on the port it holds.
fn terminal_key(program: &str, arguments: &[String], command_label: &str) -> String {
    if program == "bin/rails"
        && arguments
            .first()
            .is_some_and(|argument| argument == "server")
    {
        "bin/rails server".to_string()
    } else {
        command_label.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action_names(items: &[MenuItem]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item {
                MenuItem::Separator => "-".to_string(),
                MenuItem::Action {
                    name,
                    disabled: true,
                    ..
                } => format!("{name} (disabled)"),
                MenuItem::Action { name, .. } => name.to_string(),
                MenuItem::Submenu(menu) if menu.disabled => format!("{} > (disabled)", menu.name),
                MenuItem::Submenu(menu) => format!("{} >", menu.name),
                MenuItem::SystemMenu(_) => "system".to_string(),
            })
            .collect()
    }

    #[test]
    fn test_long_running_commands() {
        let arguments = |list: &[&str]| {
            list.iter()
                .map(|argument| argument.to_string())
                .collect::<Vec<_>>()
        };
        assert!(runs_until_stopped(&arguments(&["app", "logs", "-f"])));
        assert!(runs_until_stopped(&arguments(&[
            "app",
            "exec",
            "--interactive",
            "--reuse",
            "bash"
        ])));
        assert!(!runs_until_stopped(&arguments(&[
            "app",
            "logs",
            "--lines=100"
        ])));
        assert_eq!(
            terminal_key(
                "bin/rails",
                &arguments(&["server", "--port=3001"]),
                "bin/rails server --port=3001"
            ),
            "bin/rails server"
        );
        assert_eq!(
            terminal_key("bin/rails", &arguments(&["test"]), "bin/rails test"),
            "bin/rails test"
        );
    }

    #[test]
    fn test_disable_unavailable_items() {
        let tools = InstalledTools {
            gems: ["rails", "tailwindcss-rails"]
                .map(str::to_string)
                .into_iter()
                .collect(),
            kamal_config: false,
        };
        let mut items = vec![
            MenuItem::action("Migrate", zed_actions::rails::DatabaseMigrate),
            MenuItem::separator(),
            MenuItem::submenu(Menu::new("Solid Queue").items([
                MenuItem::action("Start", zed_actions::rails::SolidQueueStart),
                MenuItem::action("Check", zed_actions::rails::SolidQueueCheck),
            ])),
            MenuItem::separator(),
            MenuItem::submenu(Menu::new("Tailwind").items([
                MenuItem::action("Build", zed_actions::rails::TailwindBuild),
                MenuItem::separator(),
                MenuItem::action("Dart Sass", zed_actions::rails::DartSassBuild),
            ])),
            MenuItem::submenu(
                Menu::new("Kamal").items([MenuItem::action("Deploy", zed_actions::kamal::Deploy)]),
            ),
            MenuItem::separator(),
            MenuItem::action("Bundle Install", zed_actions::bundle::Install),
        ];
        disable_unavailable_items(&mut items, &tools);
        assert_eq!(
            action_names(&items),
            [
                "Migrate",
                "-",
                "Solid Queue > (disabled)",
                "-",
                "Tailwind >",
                "Kamal > (disabled)",
                "-",
                "Bundle Install"
            ]
        );
        let MenuItem::Submenu(tailwind) = &items[4] else {
            panic!("expected the Tailwind submenu");
        };
        assert_eq!(
            action_names(&tailwind.items),
            ["Build", "-", "Dart Sass (disabled)"]
        );

        let with_kamal = InstalledTools {
            gems: BTreeSet::new(),
            kamal_config: true,
        };
        assert!(with_kamal.allows("kamal::Deploy"));
        assert!(!with_kamal.allows("rails::InstallImportmap"));
        assert!(with_kamal.allows("rails::DatabaseMigrate"));
    }
}
