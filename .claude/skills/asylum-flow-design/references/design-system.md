# Design system do Asylum

Fonte: `design/asylum/openpencil/Asylum.fig`, importado do Penpot em 2026-10-31. O tema do app é o Polar Dark (`~/.config/zed/themes/polar-dark.json`). Se o arquivo mudar, confira com `openpencil variables <arquivo>` e `get_components` antes de confiar nesta página.

## Sumário
- Organização do arquivo
- Variáveis (cor, espaço, raio)
- Tipografia
- Superfícies e sombras
- Componentes
- Do board para o código
- Anatomia dos boards de feature

## Organização do arquivo

As páginas "00 · …" são o design system e as páginas numeradas são as features. O padrão é o mesmo do Organizadin.

| Página | Conteúdo |
|---|---|
| 00 · Fundamentos | board "Design System — Asylum": amostras de cor ligadas às variáveis, escala tipográfica, espaçamento e raios |
| 00 · Brand | marca e ícone por perfil |
| 00 · Ícones | "Icons — Asylum": os 241 componentes `asylum / <nome>` |
| 00 · Botões | Button, Icon Button |
| 00 · Inputs e controles | Input, Select, Toggle, Checkbox, Radio, Segment, Chip, mais o board "Specs — select / dropdown" |
| 00 · Navegação | Tab, Profile Chip, Statusbar, menus |
| 00 · Superfícies | Island, Card, modais, popovers, Tooltip |
| 00 · Feedback e estados | Pill, Badge, Message, Empty Icon |
| 01 · Workspace … 12 · Docker | uma página por feature: 01 Workspace, 02 Perfis, 03 Repo, 04 Agentes, 05 Plan mode, 06 Banco de dados, 07 API client, 08 Devices, 09 ClickUp, 10 CloudWatch, 11 Elasticsearch, 12 Docker |

Feature nova ganha o próximo número livre ("13 · Nome"). A página "12 · Docker" é um bom exemplo recente do fluxo inteiro: telas A–D, painel do Agent e Specs, usando os componentes. Os fluxos desenhados só no Pencil (Devices/AVD, iOS simuladores, toolkit por perfil, GitHub Projects, Esteiras, Super agente) ficaram em `design/asylum/openpencil/Asylum-pencil.fig`; use-os como referência de conteúdo, não de estilo.

## Variáveis

> **Polar v2 (2026-11-07).** O app passou para os tokens da página "15 · Refinamento visual": fundo #060509; ilha, editor e terminal #100e17 (o editor deixou de ser mais escuro que a ilha); elevated/overlay #1a1824; bordas e fundos de controle em branco translúcido (border #ffffff0f, border.variant #ffffff08, border.selected #ffffff1a, element #ffffff08, hover #ffffff0d, active #ffffff14); seleção #8b5cf629 sem contorno; accent forte #7c3aed; foco da ilha #8b5cf680. Raios no código: `Radius::Xs/Sm/Md/Lg/Xl` = 4/6/8/12/16 (ilha 16). Sem linha sob cabeçalhos, abas e toolbar. Boards novos devem seguir esses valores; as variáveis abaixo ainda têm os do Polar v1 até a coleção ser atualizada.

Coleção "Polar Dark". Os nomes usam barras: `designVar('color/bg/app')`.

| Variável | Hex | Uso |
|---|---|---|
| `color/bg/editor` | #08070c | fundo mais fundo: fundo do workspace entre as ilhas, editor, campos, código |
| `color/bg/app` | #0e0d14 | ilhas (projeto, docks, status bar), boards de Specs |
| `color/bg/elevated` | #13111b | cards, composer, mensagens |
| `color/bg/overlay` | #181622 | modais, menus, popovers |
| `color/bg/hover` | #1f1c2b | hover de item |
| `color/bg/active` | #322c46 | aba ativa, item selecionado |
| `color/text/default` | #edeaf5 | títulos e texto principal |
| `color/text/body` | #c7c2d6 | texto corrido |
| `color/text/muted` | #9c96ae | descrições, metadados, abas inativas |
| `color/text/subtle` | #837c98 | placeholders, rótulos em caixa alta, dicas |
| `color/text/faint` | #322c46 | separadores de texto, desabilitado (nunca texto que precisa ser lido) |
| `color/accent/default` | #c084fc | ícone ativo, link, destaque |
| `color/accent/strong` | #6d28d9 | botão primário, título de board, foco |
| `color/accent/soft` | #2a1f3f | tile de ícone, seleção com acento |
| `color/border/default` | #1f1c2b | bordas e divisores |
| `color/border/strong` | #322c46 | borda de modal, campo, popover |
| `color/border/focus` | #6d28d9 | campo ou ilha com foco |
| `color/status/success` · `error` · `warning` · `info` | #bef264 · #fb7185 · #e8b368 · #60a5fa | estados |
| `color/syntax/string` · `function` · `number` · `keyword` | #2dd4bf · #60a5fa · #e8b368 · #c084fc | código, JSON, SQL |
| `space/1` … `space/8` | 4 · 8 · 12 · 16 · 20 · 24 · 32 | gaps e paddings |
| `radius/sm` · `md` · `lg` · `full` | 6 · 8 · 12 · 999 | botões e campos · cards e linhas · modais e ilhas · pills |

Alguns tons não têm variável e aparecem como hex nos boards: o lilás dos subtítulos de Specs (#a78bfa) e os fundos tingidos de chips e badges (#2a1215 de erro, além de verde e âmbar escuros). Ao reusar, copie de um componente existente em vez de inventar outro tom.

## Tipografia

As fontes são as do app (`~/.config/zed/settings.json`): **Bear Sans UI** na interface (`ui_font_family`) e **IBM Plex Mono** em código, caminhos, ids, atalhos e números alinhados (`buffer_font_family`). A Bear Sans UI tem só Regular (400), Medium (500) e Bold (700), sem Semi Bold: onde a tabela diz 600, use Bold. O Penpot desenhava com Inter Tight; o arquivo foi convertido em 2026-10-31. O Inter que aparece dentro das telas de celular é o app mobile, não a interface do Asylum. A escala é densa, de IDE.

| Papel | Tamanho / peso | Cor |
|---|---|---|
| Título de board de Specs | 26 / 600 | text/default |
| Subtítulo de Specs | 14 / 400 | text/muted |
| Título de card | 14 / 600 | text/default |
| Subtítulo dentro de card | 13 / 600 | #a78bfa |
| Título de modal / painel | 13–14 / 500–600 | text/default |
| Corpo, mensagens | 12.5–13 / 400 | text/body ou text/default |
| Aba, botão, select | 12–12.5 / 500 | text/muted (ativo: text/default) |
| Descrição, metadado | 11.5–12 / 400 | text/muted |
| Rótulo de seção (caixa alta) | 10.5 / 600 | text/subtle |
| Chip, badge, pill | 10.5 / 500–600 | cor do status |
| Código e caminhos | 11–12.5 mono / 400 | text/body ou syntax |

Altura de linha 1.2 em rótulos e 1.4–1.5 em texto corrido. Nada abaixo de 10.

## Superfícies e sombras

- **Workspace:** fundo `bg/editor`, padding 8, ilhas lado a lado com gap 8. Cada ilha usa `bg/app`, raio 12 e borda `border/default`; a ilha com foco troca a borda por `border/focus`.
- **Modal:** `bg/overlay`, borda `border/strong`, raio 14 (12 nos menores), sombra `0 24 64 #00000099`.
- **Menu/popover:** `bg/overlay`, borda `border/strong`, raio 10, sombra `0 12 32 #0000008C` (alguns somam `0 2 6 #00000059`).
- **Card dentro de dock ou Specs:** `bg/elevated`, borda `border/default`, raio 10–12, sem sombra.

## Componentes

Para instanciar, use `<Instance of="Nome" Prop="Valor" properties={{ label: '…' }} />`. O nome é o do conjunto, as props são as variantes e `properties` preenche os textos e flags expostos. Liste-os com `get_components`. Componente novo deve expor seus textos como propriedades (`properties` + `propertyRefs`); sem isso não dá para mudar o texto de uma instância pelo app.

| Componente | Variantes | Página |
|---|---|---|
| `Button` | `Type=Primary` · `Secondary` · `Ghost` · `Danger`; propriedades `label`, `atalho`, `atalho visível`, `ícone` (troca de instância) e `ícone visível` (padrão: escondido) | 00 · Botões |
| `Icon Button` | `State=Default` · `Active` | 00 · Botões |
| `Input` | `State=Default` · `Focus` | 00 · Inputs e controles |
| `Select` | `Type=Field` · `Inline` | 00 · Inputs e controles |
| `Toggle` | `Value=Off` · `On` | 00 · Inputs e controles |
| `Checkbox` | `Value=Off` · `On` | 00 · Inputs e controles |
| `Radio`, `Segment` | (único) | 00 · Inputs e controles |
| `Chip` | `Type=Default` · `Mono` · `Error` · `Warning` · `Locked` · `Count` | 00 · Inputs e controles |
| `Scope Chip` | `Type=Todos os perfis` · `Perfil` · `Projeto` · `Padrão` (de onde vem o valor de uma configuração) | 00 · Inputs e controles |
| `Tab` | `State=Inactive` · `Active` | 00 · Navegação |
| `Profile Chip`, `Statusbar` | (único) | 00 · Navegação |
| `Menu / Modo do agente`, `Menu / Nova thread` | exemplos de menu com seções | 00 · Navegação |
| `Container Row` | `State=Running` · `Selected` · `Paused` · `Exited` · `Restarting`; propriedades `nome`, `imagem`, `estado` | 00 · Navegação |
| `Island` | `State=Default` · `Focused` | 00 · Superfícies |
| `Card`, `Tooltip` | (único) | 00 · Superfícies |
| `Modal / Novo agente`, `Modal / Confirmar escrita` | exemplos de modal | 00 · Superfícies |
| `Popover / Status`, `Popover / Perfis` | exemplos de popover | 00 · Superfícies |
| `Pill` | `Type=Open` · `Merged` · `Draft` | 00 · Feedback e estados |
| `Badge` | `Type=Success` · `Error` · `Neutral` | 00 · Feedback e estados |
| `Message`, `Empty Icon` | (único) | 00 · Feedback e estados |
| `asylum / <nome>` | 241 ícones, 16 px, traço 1.5 | 00 · Ícones |

Os ícones usam o nome do `IconName` do código em snake_case: `asylum / git_branch` corresponde a `IconName::GitBranch`. Ícone novo exige desenhar o glifo e registrá-lo no manifesto (`script/export-asylum-icons`). Não use Iconify nem outros sets.

As telas importadas do Penpot ainda desenham à mão a maioria dos botões, chips e abas, e usam ícones antigos (`icon / file`, `icon / chevRight`…). Isso é legado: tela nova usa os componentes acima e os ícones `asylum /`.

## Do board para o código

Helpers em `crates/ui/src/components/form_controls.rs`. Quando uma peça do board não tiver helper, diga isso nas Specs.

| No board | No código |
|---|---|
| `Button` Type=Primary | `primary_button` (o `ButtonStyle::Filled` do `ui` é cinza no Polar, não serve) |
| `Button` Type=Secondary | `secondary_button` |
| ação destrutiva (Excluir, Rodar e commitar) | `destructive_button` |
| `Segment` em trilha | `segmented_control` + `segment_option` |
| `Toggle` | `toggle_switch` |
| `Checkbox` / `Radio` | `checkbox_indicator` / `radio_indicator` |
| superfície e rodapé de modal | `modal_surface` + `modal_footer` |
| campo de texto (com anel de foco) | `text_field(focused, cx)` |
| rótulo de seção em caixa alta | `section_label` / `section_header` |
| bloco agrupado de linhas (fundo levíssimo, raio 10) | `grouped_block` |
| card dentro de dock | `card` |
| estado vazio (ícone, título, descrição, ações) | `EmptyState` |
| controle que abre menu | `PopoverTriggerArea` + `PopoverMenu` |
| menu com seções | `ContextMenu::sectioned()` |

## Anatomia dos boards de feature

Uma página de feature tem três tipos de board, todos com nome descritivo e o estado entre parênteses:

1. **`Workspace — <Feature> (<estado>)`**, com 1728×1080. É o app inteiro:
   - fundo `bg/editor` com padding 8 e coluna de gap 8;
   - frame "islands" em linha: `island / project` (264), `column / center` (editor em cima, terminal embaixo) e o dock à direita (`island / dock (<feature>)`, ~384);
   - `statusbar` com 32 de altura no rodapé.

   Para criar um, comece duplicando um Workspace existente da feature mais próxima e troque só o que muda.
2. **`Agente — <Feature> (<estado>)`**, com 440×1040. É o painel do Agent:
   - abas no topo;
   - título da thread;
   - mensagens (`Message`), cards de resultado e o composer no rodapé.
3. **`Specs — <Feature>`**, com 1568 de largura, fundo `bg/app` e raio 12:
   - título 26/600 e subtítulo 14 muted;
   - cards lado a lado (`card / Onde vive`, `card / Conexão`, `card / Fases`…), cada um com título 14/600, subtítulos 13/600 lilás e texto 12 muted;
   - no rodapé, glifos novos e o que falta no código.

Os boards ficam lado a lado na página, com os estados do mesmo fluxo em sequência. Variações pequenas, como menus e popovers isolados, viram boards menores ao lado da tela onde aparecem.
