---
name: asylum-flow-design
description: Desenha fluxos e telas novas do Asylum (o fork do Zed) no OpenPencil, em design/asylum/openpencil/Asylum.fig, usando os componentes, variáveis e páginas do design system do app e a ui-ux-pro-max como base de UX. Use sempre que o usuário pedir para desenhar, propor, prototipar, mockar ou redesenhar uma tela, modal, dock, painel, menu, estado vazio ou fluxo do Asylum/fork-zed, mesmo que ele diga "no Pencil", "no Penpot", "no OpenPencil" ou só "desenha isso antes de implementar". Também vale para criar ou ajustar componentes do design system, ou revisar se um board segue o design system.
---

# Desenhar fluxos do Asylum no OpenPencil

O Asylum é um fork do Zed com UI própria (tema Polar Dark, labels em pt-BR). Todo fluxo novo nasce como board no OpenPencil e só depois vira código. O usuário compara o app com o board lado a lado e reprova telas que fogem do design system, então o board tem que usar os mesmos componentes e variáveis que o código usa.

- **Arquivo:** `design/asylum/openpencil/Asylum.fig`. Fica fora do git de propósito; não adicione ao índice.
- **Design system:** `references/design-system.md`. Leia antes de desenhar: tem as páginas, as variáveis, os componentes e a anatomia dos boards.
- **Ferramentas:** `references/openpencil-tools.md`. Leia antes da primeira escrita: o modo headless tem armadilhas que corrompem texto e página sem dar erro.

## Fluxo de trabalho

### 1. Entender o fluxo antes de abrir o arquivo

Anote para si, em poucas linhas:
- qual é a feature;
- onde a UI mora (dock, centro, modal, painel do Agent, status bar);
- quais estados existem;
- o que o usuário faz em cada estado.

Os estados que a implementação costuma improvisar são vazio, carregando, erro, sem permissão e "ainda não configurado". Desenhe-os.

Se faltar uma decisão de produto, recomende um caminho e siga. O usuário prefere recomendação direta a perguntas de múltipla escolha. Pergunte em prosa curta só quando a resposta mudar o desenho de verdade.

### 2. Consultar a ui-ux-pro-max para UX, não para visual

A `ui-ux-pro-max` dá regras de UX, acessibilidade e padrões de interação. Use-a para decidir comportamento: confirmações, erros, feedback, foco, agrupamento. O visual do Asylum já está decidido no design system.

```bash
python3 ~/.claude/plugins/cache/ui-ux-pro-max-skill/ui-ux-pro-max/*/.claude/skills/ui-ux-pro-max/scripts/search.py "<2-5 termos de UX>" --domain ux
```

- **Bons temas:** `"destructive confirmation dialog"`, `"empty state action"`, `"form validation inline error"`, `"keyboard focus modal"`, `"loading progress feedback"`.
- **Não rode** `--design-system`, `--persist` nem `--domain style|color|typography`. Eles geram um sistema genérico que conflita com o do Asylum.
- **Exceção consciente:** a ui-ux-pro-max pede corpo de 16 px e alvos de 44 px, pensando em web e mobile. O Asylum é um IDE desktop denso, com corpo de 12,5 px e alvos de 24–28 px. Siga a escala do design system.

### 3. Achar o lugar no arquivo

As páginas "00 · …" são o design system e as páginas "NN · Feature" são as features.

- **Fluxo de feature existente:** entra na página dela, ao lado dos boards do mesmo assunto.
- **Feature sem página:** ganha a próxima numeração ("12 · Nome").
- **Componente novo:** vai para a página "00 · …" da categoria.

Antes de desenhar, abra 2–3 boards vizinhos (`get_jsx` ou export PNG) para casar largura, estrutura e tom.

### 4. Desenhar com componentes e variáveis

- **Comece de um board existente.** Para tela inteira, duplique um `Workspace — <feature> (…)` e troque só o que muda. Para o painel do Agent, duplique um `Agente — …`. Isso mantém ilhas, status bar e espaçamentos exatos.
- **Peças:** use os componentes, sempre que existirem, com `<Instance of="Button" Type="Primary" />`. Os boards importados desenham botões, chips e abas à mão; não copie esse legado em telas novas.
- **Cor, raio e espaçamento:** por variável (`designVar('color/bg/overlay')`, `designVar('radius/md')`, `designVar('space/4')`). Hex só nos tons listados como sem variável.
- **Ícones:** só `asylum / <nome>` (o nome do `IconName` em snake_case). Não use `insert_icon` nem Iconify.
- **Faltou um componente?** Crie-o primeiro na página 00 certa, como conjunto de variantes `Type=…, State=…`. Anote nas Specs que ele precisa de um helper no código. Não estilize inline uma peça que vai se repetir.
- **Textos:** em pt-BR e com conteúdo realista (nomes de branch, conexão, device), nunca "Lorem ipsum". Fonte da interface: Bear Sans UI (Regular, Medium, Bold); código: IBM Plex Mono.
- **Specs:** fluxo novo ganha um board `Specs — <Feature>` no formato dos existentes (cards "Onde vive", comandos, regras e estados, fases) quando mudar comportamento.

### 5. Verificar o que desenhou

Exporte cada tela para PNG e olhe a imagem antes de dizer que terminou. Contagem de nós e `describe` não provam que a tela está certa. Exporte pelo app (`export_image`): o CLI não desenha a Bear Sans UI.

- **Comparação:** ponha a tela nova ao lado de um board vizinho da mesma feature (mesma largura de dock, mesma status bar, mesmos estados).
- **Lint:** rode `lint` nos frames novos (preset `recommended`). Corrija `no-hardcoded-colors` e contraste. Ignore `touch-target-size` abaixo de 44 px, pelo motivo do passo 2.
- **Sobreposição:** boards da página lado a lado (gap 120), sem um em cima do outro; popovers e modais só por cima do próprio board.
- **Texto estranho no PNG:** antes de mexer no desenho, leia "Fontes" e "Armadilhas do app" em `references/openpencil-tools.md`.

### 6. Entregar

Diga ao usuário:
- a página e o nome dos boards;
- uma linha por tela ou estado;
- os componentes novos;
- as decisões que você tomou sozinho.

Mostre os PNGs exportados. Se algo do board não tem helper no código (tabela em `references/design-system.md`), avise: isso vira trabalho extra na implementação. Se gravou pelo CLI, lembre o usuário de reabrir o arquivo no app sem salvar a aba antiga.
