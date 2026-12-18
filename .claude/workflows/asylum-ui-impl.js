export const meta = {
  name: 'asylum-ui-impl',
  description: 'Implement an approved Asylum board: audit existing components, implement with reuse, review for duplication and comments, fix',
  whenToUse: 'Turning an approved OpenPencil board of the Asylum fork into GPUI code. args: {task, spec, files, crates}',
  phases: [
    { title: 'Audit', detail: 'find reusable components and duplicates' },
    { title: 'Implement', detail: 'write the change following the audit' },
    { title: 'Review', detail: 'reuse/duplication and comments/i18n/correctness lenses' },
    { title: 'Fix', detail: 'apply confirmed findings and re-run clippy' },
  ],
}

const RULES = `Rules for this task:
- Before writing any UI, check what already exists: crates/ui/src/components (form_controls.rs: primary_button, secondary_button, text_field, focus_ring, segmented_control, modal_surface, modal_footer; section.rs: section_label, section_header, grouped_block, card, EmptyState; header_bar.rs; Radius in styles/radius.rs). Reuse them; never hand-roll a styled button, field, card or empty state.
- When the change makes a local helper duplicate a ui component, delete the local helper and use the shared one.
- Do not write comments that describe what the code does. Only a short "why" for something non-obvious.
- Every user-facing string goes through i18n::t! with keys added to BOTH assets/locales/en/<file>.json and assets/locales/pt-BR/<file>.json (pt-BR uses "dispositivo", not "device"). Remove keys that become unused.
- Builds: prefix cargo/clippy with CARGO_INCREMENTAL=0 HOST_CC=cc HOST_CXX=c++ CC=/usr/bin/cc CXX=/usr/bin/c++ (incremental caches filled the disk). Run only ./script/clippy for the crates in scope; no extra debug builds or test runs of unrelated crates. Lint with ./script/clippy -p <crate> (it denies warnings). Do not commit.`

const AUDIT = {
  type: 'object',
  properties: {
    reuse: { type: 'array', items: { type: 'string' }, description: 'existing components/helpers to use, with file paths' },
    duplicates: { type: 'array', items: { type: 'string' }, description: 'local code that duplicates a shared component and should go' },
    missing: { type: 'array', items: { type: 'string' }, description: 'pieces with no shared component; say whether to add one to ui or keep local' },
    strings: { type: 'array', items: { type: 'string' }, description: 'i18n keys to add/change/remove with en and pt-BR text' },
    plan: { type: 'string' },
  },
  required: ['reuse', 'duplicates', 'missing', 'strings', 'plan'],
}

const FINDINGS = {
  type: 'object',
  properties: {
    findings: {
      type: 'array',
      items: {
        type: 'object',
        properties: {
          file: { type: 'string' },
          line: { type: 'number' },
          issue: { type: 'string' },
          fix: { type: 'string' },
        },
        required: ['file', 'issue', 'fix'],
      },
    },
  },
  required: ['findings'],
}

const { task, spec, files, crates } = args
const context = `Task: ${task}\n\nApproved design spec:\n${spec}\n\nFiles in scope: ${files.join(', ')}\nCrates to lint: ${crates.join(', ')}`

phase('Audit')
const audit = await agent(
  `${context}\n\n${RULES}\n\nRead the files in scope and the ui components listed in the rules. Do not edit anything. Report which shared components cover each piece of the spec, what local code duplicates them, what has no shared component, and the i18n changes. End with a concrete step-by-step plan.`,
  { label: 'audit', phase: 'Audit', schema: AUDIT },
)

phase('Implement')
const implementation = await agent(
  `${context}\n\n${RULES}\n\nAudit result (follow it):\n${JSON.stringify(audit, null, 2)}\n\nImplement the change. Then run ./script/clippy -p for each crate in scope until it is clean. Return a short summary of what changed per file and the final clippy result.`,
  { label: 'implement', phase: 'Implement' },
)

phase('Review')
const LENSES = [
  'reuse and duplication: is any styled element hand-rolled where a ui component exists? Is any local helper now a duplicate? Is anything left unused (functions, imports, i18n keys)?',
  'comments, i18n and correctness: comments that only describe code, strings not going through t!, keys missing from en or pt-BR, Portuguese/English mixed in pt-BR, behavior that deviates from the spec, error handling that silently drops errors.',
]
const reviews = await parallel(LENSES.map((lens, index) => () =>
  agent(
    `${context}\n\n${RULES}\n\nReview the uncommitted diff (git diff) for this task through one lens only: ${lens}\nThe working tree also holds uncommitted changes from earlier tasks; review only the hunks that belong to this task's scope.\nReport only concrete, verified problems with the exact fix. An empty list is a valid answer.`,
    { label: `review:${index === 0 ? 'reuse' : 'comments-i18n'}`, phase: 'Review', schema: FINDINGS },
  ),
))
const findings = reviews.filter(Boolean).flatMap(review => review.findings)
log(`${findings.length} review findings`)

phase('Fix')
let fixSummary = 'no findings'
if (findings.length > 0) {
  fixSummary = await agent(
    `${context}\n\n${RULES}\n\nApply these review findings when you confirm them against the code (skip and say why when one is wrong):\n${JSON.stringify(findings, null, 2)}\n\nThen run ./script/clippy -p for each crate in scope until clean. Return what you applied, what you skipped, and the clippy result.`,
    { label: 'fix', phase: 'Fix' },
  )
}

return { audit, implementation, findings, fixSummary }
