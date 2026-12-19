# Plano 14 — Plataforma: Central × Código

Boards: página "25 · Plataforma" (Hoje, Agente, Código, Specs) e os componentes "Botões / Navegação / Superfícies / Feedback — Plataforma" nas páginas 00. PNGs em `design/asylum/exports/25-plataforma-*.png`. Ícones do estilo A em `ICONS.md`.
Antes de tudo: as duas linhas `> [!IMPORTANT]` no topo do README.md (regra do CLAUDE.md).

Uma janela tem dois modos. Na **Central** ficam a equipe de agentes, os pedidos, as rotinas e os projetos, numa ilha grande, sem árvore de arquivos e sem status bar de IDE. O **Código** é o workspace atual, inteiro, aberto no projeto escolhido na Central.

## Decisões
- Atalhos: `cmd-shift-1` (Central) e `cmd-shift-2` (Código). Os boards mostram ⌘1/⌘2, mas `cmd-1`/`cmd-2` já ativam painéis e `ctrl-cmd-n` ativa cenas. O rótulo do Mode Switch vem do keybinding real, então mostra ⇧⌘1/⇧⌘2.
- O modo é por janela e fica salvo na sessão do workspace. Janela nova abre no Código; a Central é opt-in até a fase 2 estar validada.
- O `workspace` não conhece o `agent_ui`: ele guarda `WorkspaceMode` e uma fábrica registrada por global (`register_central_view`). O `agent_ui` registra a view da Central (`agent_ui/src/central.rs`) no `init`.
- Componentes novos ficam no `ui`, em arquivos que já existem (`form_controls.rs`, `section.rs`), e só entram com quem os chame. O rascunho anterior está em `.git/asylum-plataforma-components.patch`.

## Fase 0 — componentes e modo
- `ui`: `platform_button` (Primary claro, Secondary, Ghost, Ai, Danger; 32 px, raio 10, texto 13), `round_icon_button`, `composer_surface`, `NavItem` (contagem opcional), `mode_switch` + `mode_option` (ícone e atalho), `platform_group` (sobre `card`, raio 16) + `GroupedRow`, `agent_avatar` (cor fixa por agente via `stable_name_hash`) e `agent_state_pill` com `StatusTone::Accent`.
- `workspace`: `WorkspaceMode { Central, Code }`, ações `ShowCentral` / `ShowCode` / `ToggleMode`, `register_central_view`. No modo Central o `render` desenha a barra de título e a view registrada ocupando a janela, sem docks nem status bar. Mode Switch no topo da ilha do projeto no Código.

## Fase 1 — casca da Central
- `agent_ui/src/central.rs`: view `CentralView` com barra lateral direto no fundo (Mode Switch, "Buscar ou pedir algo" ⌘K → paleta de comandos, NavItems Hoje / Precisa de você (contagem de `RoutineStore::waiting_for_you`) / Agentes / Rotinas e fluxos / Threads, Projetos recentes com estado, card de rotinas ativas + tokens de hoje + pausar tudo, perfil e configurações) e a ilha à direita com a página ativa.
- Páginas que reaproveitam o que existe: Agentes = `TaskAgentsView`, Rotinas e fluxos = `RoutinesView`, Threads = histórico de threads do agente. Precisa de você = lista dos pedidos pendentes. Projeto clicado abre no modo Código.

## Fase 2 — Hoje
- Cabeçalho (data, "Bom dia. N coisas esperam por você.", resumo das execuções desde o início do dia), Pausar todos e Nova rotina.
- Ordem fixa: Precisa de você (cards com Aprovar / Ver o que mudou / Descartar), Rodando agora (progresso e Parar), Concluído hoje. Lateral: Equipe (avatar, papel, modelo, estado) e Mais tarde (`upcoming_runs`).
- Estados: nenhum agente, tudo em dia, limite de tokens, pausado, erro de provedor.

## Fase 3 — pedir e página do agente
- Composer no topo do Hoje: `@` chama um agente, chip escolhe o projeto, enviar cria a thread com o agente.
- Página do agente (board Agente): cabeçalho com avatar e estado, abas Atividade / Instruções / Quando rodar / Ferramentas / Limites, lateral Modelo / Fila / Quando roda / Esta semana.
- Ponte no Código: o chip da status bar mostra o último evento da equipe e quantos pedidos esperam.

## Cada fase termina com
- `cargo check` e `./script/clippy` limpos nos crates tocados; testes do que tem lógica (modo salvo, contagens, ordenação do Hoje).
- Textos via `i18n::t!` (en + pt-BR); PNG do board ao lado do app para conferir.
- Commit por fase só quando você pedir; push só quando você pedir (push em main gera release).
