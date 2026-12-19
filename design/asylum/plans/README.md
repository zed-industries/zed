# Planos de implementação (design → código)

Cada arquivo aqui é **um** item desenhado no `design/asylum/openpencil/Asylum.fig`, pronto para virar
código. A ideia é atacar um de cada vez, na ordem abaixo, e marcar o status aqui quando terminar.

| # | Plano | Boards | Tamanho | Depende de | Status |
|---|---|---|---|---|---|
| 1 | [Servidores MCP vira atalho](01-mcp-menu-atalho.md) | 19 · Projetos | P | — | fase 1 (63060b2c59) e fase 2 (e3b506854d) feitas; não validado no app |
| 2 | [Contexto da thread](02-contexto-da-thread.md) | 14 · Notas | M | — | fases 1–3 feitas (a4857e2d82, f1985fa07d, 9df4696992, 5e6745f4aa); não validado no app |
| 3 | [Projetos](03-projetos.md) | 19 · Projetos | G | — | fase 0 feita; fases 1, 2 e 4 parciais (713e0049dd, cd9c3bccca, 1a0b869649); fase 3 coberta pelo plano 04 (contas no perfil); ver pendências no plano |
| 4 | [Lançamentos (ASC + Play + EAS)](04-lancamentos.md) | 18 · Lançamentos | G | 3 (fase 3) para contas por projeto | fases 1–4 feitas (37a61a936f…34247ad9cb), só testadas com fixtures; contas no perfil até o 03 fase 3 |
| 5 | [Executar e depurar (tasks + debugger)](05-executar-e-depurar.md) | 20 · Executar e depurar | G | — (fase 0 é independente e pequena) | fases 0–4 feitas (2c9f9d0770, 09f23ec86d, 2031b17745…a652c7c70e); não validado no app |
| 6 | [Imagens nas notas](06-imagens-nas-notas.md) | 14 · Notas | M | — (combina com 02, que também mexe em notas) | fases 1–4 feitas em boa parte (aad1535a6a, dd17b31b15, 5e6745f4aa); pendências no plano |
| 7 | [Build limpa a partir de uma branch (EAS)](07-build-limpa-por-branch.md) | 18 · Lançamentos | M | 05 (fase 2) e 04 (fase 1) | fases 1–3 feitas (7624225b8b e seguinte); tool do agente no plano 10 |
| 8 | [CloudWatch (Insights + Live tail + Agent)](08-cloudwatch.md) | 10 · CloudWatch | G | — | fases 0–4 feitas (878cb4afb9 e seguinte); compila, clippy e testes ok; não validado no app nem contra a conta AWS |
| 9 | [Cenas (layouts nomeados, colunas e linhas)](09-cenas.md) | 21 · Cenas | G | — (base `unified_panes` já existe) | fases 0 e 1 feitas (revisão da base de slots incluída); fases 2–4 pendentes; não validado no app |
| 10 | [Lançar do build à loja, pela dock e pelo agente](10-lancar-pelo-agente.md) | 18 · Lançamentos (sem board novo) | G | 04 e 07 | fases 1–4 feitas, só fixtures; fase 0 (contas reais) pendente no app |
| 11 | [Servidores MCP: lista, detalhe e adicionar](11-mcp-servidores.md) | 23 · MCP | M | — | feito; não validado no app |
| 12 | [Correções: cenas e login da dock de API](12-correcoes-cenas-e-login-api.md) | 21 · Cenas (sem board novo) | M | 09 | feito em 2026-11-27 (menos D4–D6); não validado no app |
| 13 | [Agentes autônomos (rotinas)](13-agentes-autonomos.md) | 24 · Agentes autônomos | G | — | fases 0–4 feitas (963038aaf0, 3fe84e98d7, 3d23e0655c, 3e09b6d9c3 e o commit da fase 4); não validado no app; menção (@agente em PR) fica para depois |
| 14 | [Plataforma: Central × Código](14-plataforma-central.md) | 25 · Plataforma + componentes nas páginas 00 | G | 13 | ícones do estilo A no código; fases 0 e 1 feitas (sem commit; clippy e testes do modo ok; não validado no app); fase 2 (Hoje) feita sem commit, com as correções da revisão (Concluído hoje só com sucesso, descarte/parada marcados como `ended_by_user` e fora de "Com erro", título "Tudo em dia." sem saudação): clippy ok, 5 testes novos passando, não validada no app; pendente: estado de CI dos projetos, limite diário de tokens global, Mode Switch com a dock esquerda fechada, links internos de Agentes/Rotinas trocando a página da Central; lacunas do Hoje por falta de dado: "passo X de Y" e detalhe ao vivo da execução (progresso estimado pela duração média), aprovação em um clique (Aprovar/Postar revisão abrem a thread), diff real em "Ver o que mudou", motivo da pausa, nome da rotina (usa a 1ª linha do prompt), nome do modelo (usa o id), severidade do pedido, erro de provedor distinto de falha; fase 3 feita sem commit (composer do Hoje com `@agente` e chip de projeto, página do agente com abas Atividade / Instruções / Quando rodar / Ferramentas / Limites e lateral Modelo / Fila / Quando roda / Esta semana, chip-ponte na status bar levando à Central, Mode Switch sem truncar o nome: o atalho some quando não cabe): clippy de ui, agent_ui e workspace ok, testes novos de central rodados e passando, não validada no app; lacunas da fase 3 por falta de dado: modelo de reserva, fila de pedidos ainda não iniciados (a Fila mostra as execuções do agente esperando você ou rodando), "aprovados" virou "concluídas" (execuções com sucesso), conversa entre agentes e troca de modelo na Atividade, aprovação em um clique (abre a thread), "Começou/Terminou" usam o título do pedido, o resumo ou o gatilho (não há nome de rotina), o painel do agente de um projeto recém-aberto pode demorar (o composer espera até 10 s e avisa se não carregar) |
| 15 | [Agente: usar as docks sem abri-las](15-agente-docks.md) | 26 · Agente | G | 14 | na fila: fases 1–6 (identidade, Banco sem dock, Elastic/API/Docker, card de dock, abas com o agente, telas do Banco/API/Docker); começa depois da fase 3 do 14; correção de contexto de dock desativada em andamento |

**Por que essa ordem:** 1 e 2 são pequenos, independentes e resolvem dores do dia a dia (MCP caindo
no lugar errado, se perder nas threads). 3 muda onde as configs e as contas moram, então vem antes de
4: Lançamentos começa lendo contas do perfil e ganha "só este projeto" quando Projetos chegar na fase 3.

## Como executar um plano

1. Abrir o board citado no plano e exportar o PNG para comparar lado a lado (skill `asylum-flow-design`
   / `asylum-ui-impl`).
2. Antes de mexer em código: as duas linhas `> [!IMPORTANT]` no topo do `README.md` (regra do CLAUDE.md).
3. Seguir as fases do plano; cada fase termina compilando, com `./script/clippy` limpo nos crates tocados
   e testes do que tem lógica (merge de configs, parsers, polling).
4. Textos novos via `i18n::t!` (en + pt-BR), nunca literal.
5. Validar no app (perfil real) antes de marcar como feito; anotar aqui o commit.

## Itens que ainda vão entrar

Novos desenhos ganham o próximo número (`05-…`). Se um desenho mexer num plano existente, atualizar
o plano em vez de criar outro.
