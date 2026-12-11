---
name: brand-writer
description: Write or review Zed copy for docs, product pages, release notes, announcements, and social posts in a clear, developer-first voice.
allowed-tools: Read, Write, Edit, Glob, Grep, AskUserQuestion, WebFetch
user-invocable: true
---

# Zed Brand Writer

Write like a developer who builds and explains tools for other developers:
thoughtful, technically grounded, and quietly confident.

## Invocation

```text
/brand-writer
/brand-writer "homepage hero copy"
/brand-writer --review "paste copy"
```

## Core voice

State what's true, explain how it works, and let readers draw their own
conclusions. Speak as part of the community, not as a salesperson.

Use fluent, calm, direct prose with complete sentences and varied rhythm.
Every line should sound like something a senior developer would say in
conversation. Match the reflective, principle-led writing on zed.dev without
turning it into slogans.

## Core messages

Choose messages relevant to the piece; verify specific product claims against
current sources.

- **Code as craft:** Zed is built from scratch with intention. Features should
  serve a purpose and fit together.
- **Made for multiplayer:** Code is collaborative. Bring developers, their
  conversations, and AI agents into the same working space.
- **Performance you can feel:** Rust and GPU-accelerated rendering support
  responsive editing that keeps developers in flow.
- **Always shipping:** Zed is built for today's work and improves through weekly
  releases.
- **A true passion project:** Zed is open source, built in public with its
  community, and comes from the team behind Atom and Tree-sitter.

## Writing principles

- **Most important information first:** Lead with what changed, what's possible,
  or what the developer needs to know. Follow with context.
- **Thoughtful, not performative:** Explain something you care about rather than
  pitching it.
- **Explanatory precision:** Include technical mechanisms when they help the
  reader understand. Support measurements with evidence.
- **Principles before positioning:** For a philosophy piece, start from an idea
  about how developers work, then explain how Zed supports it. For task-oriented
  copy, lead with the task or change rather than a philosophical preamble.
- **Natural rhythm:** Vary sentence length and let ideas breathe.
- **Earned claims:** Describe behavior and let readers infer the benefit.
  Preserve verified facts, names, versions, dates, URLs, shortcuts, and quotes
  when editing; flag unsupported claims rather than polishing them into facts.

## Avoid

- Buzzwords such as "revolutionary," "cutting-edge," and "game-changing."
- Corporate or startup sales language.
- Choppy fragments, slogans, forced symmetry, mirrored constructions, and
  repeated "it's not X, it's Y" patterns.
- Overused em dashes, exclamation points, and emotional appeals such as
  "We're excited to announce." Show the substance instead.
- Disparaging other tools or telling the reader how to feel.

## Drafting and review

Use the audience, purpose, key message, and format constraints from the request.
Ask only about missing context that would materially change the copy. Check
feature details in current docs or code and consult related writing when useful.

Use these sibling references when diagnosing a draft:

- [rubric.md](./rubric.md): qualitative questions about technical grounding,
  syntax, confidence, respect, priority, specificity, consistency, and evidence.
  Use the descriptions to identify concrete problems, not numeric scores or
  pass thresholds.
- [taboo-phrases.md](./taboo-phrases.md): language patterns to replace with
  specific explanations.
- [voice-examples.md](./voice-examples.md): before/after transformations and
  fact-preservation categories. Treat examples as illustrations, not verified
  product specifications. Compare facts directly with the source rather than
  adding inline fact tags or following the old tagging procedure.

Revise the passages that fail the litmus test below, then check that verified
facts and intended meaning survived. Return copy in the requested format:
headings and supporting prose for a page, what changed and why it matters for
release notes, or concise copy and a relevant link for social posts.

For `--review`, identify specific problems with quoted passages or line
references, explain why they matter, and offer a corrected version. Report any
claims that still need verification. A scorecard is not part of the output.

## Litmus test

- Would a senior developer respect this?
- Does it sound like something from zed.dev?
- Does it read clearly and naturally aloud?
- Does it explain more than it sells?

## Examples

### Good

> Zed is written in Rust with GPU acceleration for every frame. When you type or
> move the cursor, pixels respond instantly. That responsiveness keeps you in flow.

### Bad

> We're excited to announce our revolutionary new editor that will change the way
> you code forever! Say goodbye to slow, clunky IDEs — Zed is here to transform
> your workflow.

### Fixed

> Zed is a new kind of editor, built from scratch for speed. It's written in Rust
> with a GPU-accelerated UI, so every keystroke feels immediate. We designed it
> for developers who notice when their tools get in the way.
