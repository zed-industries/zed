use client::{Client, UserStore};
use codestral::{CodestralEditPredictionDelegate, load_codestral_api_key};
use collections::HashMap;
use copilot::CopilotEditPredictionDelegate;
use edit_prediction::{EditPredictionModel, ZedEditPredictionDelegate, fim};
use editor::{EditPredictionRequestTrigger, Editor};
use gpui::{AnyWindowHandle, App, AppContext as _, Context, Entity, WeakEntity};
use language::language_settings::{
    EditPredictionPromptFormat, EditPredictionProvider, all_language_settings,
};

use settings::SettingsStore;
use std::{cell::RefCell, rc::Rc, sync::Arc};
use ui::Window;

pub fn init(client: Arc<Client>, user_store: Entity<UserStore>, cx: &mut App) {
    edit_prediction::EditPredictionStore::global(&client, &user_store, cx);

    let editors: Rc<RefCell<HashMap<WeakEntity<Editor>, AnyWindowHandle>>> = Rc::default();
    cx.observe_new({
        let editors = editors.clone();
        let client = client.clone();
        let user_store = user_store.clone();
        move |editor: &mut Editor, window, cx: &mut Context<Editor>| {
            if !editor.mode().is_full() {
                return;
            }

            let Some(window) = window else {
                return;
            };

            let editor_handle = cx.entity().downgrade();
            cx.on_release({
                let editor_handle = editor_handle.clone();
                let editors = editors.clone();
                move |_, _| {
                    editors.borrow_mut().remove(&editor_handle);
                }
            })
            .detach();

            editors
                .borrow_mut()
                .insert(editor_handle, window.window_handle());
            let provider_config = edit_prediction_provider_config_for_settings(cx);
            assign_edit_prediction_provider(
                editor,
                provider_config,
                EditPredictionRequestTrigger::EditorCreated,
                &client,
                user_store.clone(),
                window,
                cx,
            );
        }
    })
    .detach();

    cx.on_action(clear_edit_prediction_store_edit_history);

    cx.subscribe(&user_store, {
        let editors = editors.clone();
        let client = client.clone();

        move |user_store, event, cx| match event {
            client::user::Event::PrivateUserInfoUpdated
            | client::user::Event::OrganizationChanged => {
                let provider_config = edit_prediction_provider_config_for_settings(cx);
                assign_edit_prediction_providers(
                    &editors,
                    provider_config,
                    EditPredictionRequestTrigger::UserInfoChanged,
                    &client,
                    user_store,
                    cx,
                );
            }
            _ => {}
        }
    })
    .detach();

    cx.observe_global::<SettingsStore>({
        let mut previous_config = edit_prediction_provider_config_for_settings(cx);
        move |cx| {
            let new_provider_config = edit_prediction_provider_config_for_settings(cx);

            if new_provider_config != previous_config {
                telemetry::event!(
                    "Edit Prediction Provider Changed",
                    from = previous_config.map(|config| config.name()),
                    to = new_provider_config.map(|config| config.name())
                );

                previous_config = new_provider_config;
                assign_edit_prediction_providers(
                    &editors,
                    new_provider_config,
                    EditPredictionRequestTrigger::ProviderChanged,
                    &client,
                    user_store.clone(),
                    cx,
                );
            }
        }
    })
    .detach();
}

fn edit_prediction_provider_config_for_settings(cx: &App) -> Option<EditPredictionProviderConfig> {
    let settings = &all_language_settings(None, cx).edit_predictions;
    let provider = settings.provider;
    match provider {
        EditPredictionProvider::None | EditPredictionProvider::RetiredMercury => None,
        EditPredictionProvider::Copilot => Some(EditPredictionProviderConfig::Copilot),
        EditPredictionProvider::Zed => {
            Some(EditPredictionProviderConfig::Zed(EditPredictionModel::Zeta))
        }
        EditPredictionProvider::Codestral => {
            codestral::codestral_api_url(cx).map(|_| EditPredictionProviderConfig::Codestral)
        }
        EditPredictionProvider::Ollama | EditPredictionProvider::OpenAiCompatibleApi => {
            let custom_settings = if provider == EditPredictionProvider::Ollama {
                settings.ollama.as_ref()?
            } else {
                settings.open_ai_compatible_api.as_ref()?
            };

            let mut format = custom_settings.prompt_format;
            if format == EditPredictionPromptFormat::Infer {
                if let Some(inferred_format) = fim::infer_prompt_format(&custom_settings.model) {
                    format = inferred_format;
                } else {
                    // todo: notify user that prompt format inference failed
                    return None;
                }
            }

            if matches!(format, EditPredictionPromptFormat::Zeta(_)) {
                Some(EditPredictionProviderConfig::Zed(EditPredictionModel::Zeta))
            } else if format == EditPredictionPromptFormat::Sweep {
                Some(EditPredictionProviderConfig::Zed(
                    EditPredictionModel::SweepPrompt,
                ))
            } else {
                Some(EditPredictionProviderConfig::Zed(
                    EditPredictionModel::Fim { format },
                ))
            }
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum EditPredictionProviderConfig {
    Copilot,
    Codestral,
    Zed(EditPredictionModel),
}

impl EditPredictionProviderConfig {
    fn name(&self) -> &'static str {
        match self {
            EditPredictionProviderConfig::Copilot => "Copilot",
            EditPredictionProviderConfig::Codestral => "Codestral",
            EditPredictionProviderConfig::Zed(model) => match model {
                EditPredictionModel::Zeta => "Zeta",
                EditPredictionModel::Fim { .. } => "FIM",
                EditPredictionModel::SweepPrompt => "Sweep Prompt",
            },
        }
    }
}

fn clear_edit_prediction_store_edit_history(_: &edit_prediction::ClearHistory, cx: &mut App) {
    if let Some(ep_store) = edit_prediction::EditPredictionStore::try_global(cx) {
        ep_store.update(cx, |ep_store, _| ep_store.clear_history());
    }
}

fn assign_edit_prediction_providers(
    editors: &Rc<RefCell<HashMap<WeakEntity<Editor>, AnyWindowHandle>>>,
    provider_config: Option<EditPredictionProviderConfig>,
    trigger: EditPredictionRequestTrigger,
    client: &Arc<Client>,
    user_store: Entity<UserStore>,
    cx: &mut App,
) {
    if provider_config == Some(EditPredictionProviderConfig::Codestral) {
        load_codestral_api_key(cx).detach();
    }
    for (editor, window) in editors.borrow().iter() {
        _ = window.update(cx, |_window, window, cx| {
            _ = editor.update(cx, |editor, cx| {
                assign_edit_prediction_provider(
                    editor,
                    provider_config,
                    trigger,
                    client,
                    user_store.clone(),
                    window,
                    cx,
                );
            })
        });
    }
}

fn assign_edit_prediction_provider(
    editor: &mut Editor,
    provider_config: Option<EditPredictionProviderConfig>,
    trigger: EditPredictionRequestTrigger,
    client: &Arc<Client>,
    user_store: Entity<UserStore>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    // TODO: Do we really want to collect data only for singleton buffers?
    let singleton_buffer = editor.buffer().read(cx).as_singleton();

    match provider_config {
        None => {
            editor.set_edit_prediction_provider::<ZedEditPredictionDelegate>(
                None, trigger, window, cx,
            );
        }
        Some(EditPredictionProviderConfig::Copilot) => {
            let ep_store = edit_prediction::EditPredictionStore::global(client, &user_store, cx);
            let Some(project) = editor.project().cloned() else {
                return;
            };
            let copilot =
                ep_store.update(cx, |this, cx| this.start_copilot_for_project(&project, cx));

            if let Some(copilot) = copilot {
                if let Some(buffer) = singleton_buffer {
                    copilot.update(cx, |copilot, cx| {
                        copilot.register_buffer(&buffer, cx);
                    });
                }
                let provider = cx.new(|_| CopilotEditPredictionDelegate::new(copilot));
                editor.set_edit_prediction_provider(Some(provider), trigger, window, cx);
            }
        }
        Some(EditPredictionProviderConfig::Codestral) => {
            let http_client = client.http_client();
            let provider = cx.new(|_| CodestralEditPredictionDelegate::new(http_client));
            editor.set_edit_prediction_provider(Some(provider), trigger, window, cx);
        }
        Some(EditPredictionProviderConfig::Zed(model)) => {
            let ep_store = edit_prediction::EditPredictionStore::global(client, &user_store, cx);

            if let Some(organization_configuration) =
                user_store.read(cx).current_organization_configuration()
            {
                if !organization_configuration.edit_prediction.is_enabled {
                    editor.set_edit_prediction_provider::<ZedEditPredictionDelegate>(
                        None, trigger, window, cx,
                    );

                    return;
                }
            }

            if let Some(project) = editor.project() {
                ep_store.update(cx, |ep_store, cx| {
                    ep_store.set_edit_prediction_model(model);
                    if let Some(buffer) = &singleton_buffer {
                        ep_store.register_buffer(buffer, project, cx);
                    }
                });

                let provider = cx.new(|cx| {
                    ZedEditPredictionDelegate::new(
                        project.clone(),
                        singleton_buffer,
                        &client,
                        &user_store,
                        cx,
                    )
                });
                editor.set_edit_prediction_provider(Some(provider), trigger, window, cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor::MultiBuffer;
    use gpui::{BorrowAppContext, TestAppContext};
    use settings::{EditPredictionPromptFormatContent, EditPredictionProvider, SettingsStore};
    use workspace::AppState;

    #[gpui::test]
    fn test_saved_mercury_settings_leave_predictions_disconnected(cx: &mut App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        for settings in [
            r#"{"edit_predictions":{"provider":"mercury","mercury":{"prediction_debounce":75}}}"#,
            r#"{"edit_predictions":{"provider":{"experimental":"mercury"}}}"#,
        ] {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(settings, cx)
                    .expect("Mercury settings should load");
            });
            assert_eq!(
                all_language_settings(None, cx).edit_predictions.provider,
                EditPredictionProvider::RetiredMercury
            );
            assert!(edit_prediction_provider_config_for_settings(cx).is_none());
        }
    }

    #[gpui::test]
    async fn test_sweep_prompt_format_routes_to_sweep_prompt_model(cx: &mut TestAppContext) {
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            client::init(&app_state.client, cx);
            language_model::init(cx);
            app_state
        });

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.edit_predictions =
                        Some(settings::EditPredictionSettingsContent {
                            provider: Some(EditPredictionProvider::OpenAiCompatibleApi),
                            open_ai_compatible_api: Some(
                                settings::CustomEditPredictionProviderSettingsContent {
                                    api_url: Some(
                                        "http://localhost:8080/v1/completions".to_string(),
                                    ),
                                    model: Some("sweep-next-edit-1.5b".to_string()),
                                    prompt_format: Some(EditPredictionPromptFormatContent::Sweep),
                                    ..Default::default()
                                },
                            ),
                            ..Default::default()
                        });
                });
            });
        });

        let config = cx.update(|cx| edit_prediction_provider_config_for_settings(cx));
        assert!(
            matches!(
                config,
                Some(EditPredictionProviderConfig::Zed(
                    EditPredictionModel::SweepPrompt,
                ))
            ),
            "expected self-hosted sweep prompt format to route to SweepPrompt"
        );

        let provider_name = config.map(|config| config.name());
        assert_eq!(provider_name, Some("Sweep Prompt"));

        drop(app_state);
    }

    #[gpui::test]
    async fn test_ollama_provider_routes_to_fim_model(cx: &mut TestAppContext) {
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            client::init(&app_state.client, cx);
            language_model::init(cx);
            app_state
        });

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.edit_predictions =
                        Some(settings::EditPredictionSettingsContent {
                            provider: Some(EditPredictionProvider::Ollama),
                            ollama: Some(settings::OllamaEditPredictionSettingsContent {
                                api_url: Some("http://localhost:11434".to_string()),
                                model: Some("qwen2.5-coder:3b".to_string().into()),
                                prompt_format: Some(EditPredictionPromptFormatContent::Infer),
                                ..Default::default()
                            }),
                            ..Default::default()
                        });
                });
            });
        });

        let config = cx.update(|cx| edit_prediction_provider_config_for_settings(cx));
        assert!(
            matches!(
                config,
                Some(EditPredictionProviderConfig::Zed(
                    EditPredictionModel::Fim {
                        format: EditPredictionPromptFormat::Qwen,
                    }
                ))
            ),
            "expected qwen2.5-coder model to infer the Qwen FIM prompt format"
        );

        let provider_name = config.map(|config| config.name());
        assert_eq!(provider_name, Some("FIM"));

        drop(app_state);
    }

    #[gpui::test]
    async fn test_ollama_without_model_is_not_configured(cx: &mut TestAppContext) {
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            client::init(&app_state.client, cx);
            language_model::init(cx);
            app_state
        });

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.edit_predictions =
                        Some(settings::EditPredictionSettingsContent {
                            provider: Some(EditPredictionProvider::Ollama),
                            ..Default::default()
                        });
                });
            });
        });

        cx.update(|cx| {
            assert!(
                all_language_settings(None, cx)
                    .edit_predictions
                    .ollama
                    .is_none(),
                "Ollama should only count as configured once the user picks a model"
            );
            assert!(edit_prediction_provider_config_for_settings(cx).is_none());
        });

        drop(app_state);
    }

    #[gpui::test]
    async fn test_subscribe_uses_stale_provider_config_after_settings_change(
        cx: &mut TestAppContext,
    ) {
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            client::init(&app_state.client, cx);
            language_model::init(cx);
            client::RefreshLlmTokenListener::register(
                app_state.client.clone(),
                app_state.user_store.clone(),
                cx,
            );
            editor::init(cx);
            app_state
        });

        // Override the default provider to None so the subscribe closure
        // captures None at init time. (The test default is Zed/Zeta1, which
        // is a no-op on project-less editors and would mask the bug.)
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.edit_predictions =
                        Some(settings::EditPredictionSettingsContent {
                            provider: Some(EditPredictionProvider::None),
                            ..Default::default()
                        });
                });
            });
        });

        cx.update(|cx| {
            init(app_state.client.clone(), app_state.user_store.clone(), cx);
        });

        // Create an editor in a window so observe_new registers it.
        let editor = cx.add_window(|window, cx| {
            let buffer = cx.new(|_cx| MultiBuffer::new(language::Capability::ReadWrite));
            Editor::new(editor::EditorMode::full(), buffer, None, window, cx)
        });

        editor
            .update(cx, |editor, _window, _cx| {
                assert!(
                    editor.edit_prediction_provider().is_none(),
                    "editor should start with no provider when settings = None"
                );
            })
            .unwrap();

        // Change settings to Codestral. The observe_global closure updates its
        // own copy of provider_config and assigns Codestral to all editors.
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.edit_predictions =
                        Some(settings::EditPredictionSettingsContent {
                            provider: Some(EditPredictionProvider::Codestral),
                            codestral: Some(settings::CodestralSettingsContent {
                                api_url: Some("https://fim.example".into()),
                                ..Default::default()
                            }),
                            ..Default::default()
                        });
                });
            });
        });

        editor
            .update(cx, |editor, _window, _cx| {
                assert!(
                    editor.edit_prediction_provider().is_some(),
                    "editor should have a provider after changing settings to Codestral"
                );
            })
            .unwrap();

        // Emit PrivateUserInfoUpdated. The subscribe closure should use the
        // CURRENT provider config (Codestral), but due to the bug it uses the
        // stale init-time value (None) and clears the provider.
        cx.update(|cx| {
            app_state.user_store.update(cx, |_, cx| {
                cx.emit(client::user::Event::PrivateUserInfoUpdated);
            });
        });
        cx.run_until_parked();

        editor
            .update(cx, |editor, _window, _cx| {
                assert!(
                    editor.edit_prediction_provider().is_some(),
                    "BUG: subscribe closure used stale provider_config (None) instead of current (Codestral)"
                );
            })
            .unwrap();
    }
}
