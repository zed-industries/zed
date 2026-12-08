use crate::{FontId, FontTableTag, PlatformTextSystem};
use gpui_util::collections::{FxHashMap, FxHashSet};
use std::{collections::VecDeque, sync::Arc};

const ASCII_PRINTABLE_START: u8 = b' ';
const ASCII_PRINTABLE_END: u8 = b'~';
const ASCII_PRINTABLE_COUNT: usize = (ASCII_PRINTABLE_END - ASCII_PRINTABLE_START + 1) as usize;
const ALL_PRINTABLE_ASCII_MASK: u128 = (1u128 << ASCII_PRINTABLE_COUNT) - 1;

/// Positioning tables (`GPOS`, `kern`, `kerx`) are intentionally never treated as split
/// boundaries because kerning keeps separate glyphs with their own colors and avoids text jitter
/// across color changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RunMergePolicy {
    /// Keep runs split at every decoration boundary.
    ///
    /// Used when the platform does not expose raw font tables, the font carries legacy `mort`,
    /// Graphite `Silf`, or unsupported `morx` tables, or table parsing is incomplete.
    None,
    /// Exact printable-ASCII pair interaction table parsed via `ttf-parser` from the font's
    /// OpenType `GSUB`/`GDEF` and Apple AAT `morx` tables. Bit `(after - b' ')` in
    /// `pairs[before - b' ']` is set whenever `before | after` can interact in a multi-glyph
    /// substitution rule.
    ExactAsciiPairs(Arc<[u128; ASCII_PRINTABLE_COUNT]>),
}

pub(super) fn compute_run_merge_policy(
    platform_text_system: &dyn PlatformTextSystem,
    font_id: FontId,
) -> RunMergePolicy {
    match analyze_font_ascii_pairs(platform_text_system, font_id) {
        Some(pairs) => RunMergePolicy::ExactAsciiPairs(pairs),
        None => RunMergePolicy::None,
    }
}

/// Parses the font's OpenType `GSUB`/`GDEF` and Apple AAT `morx` substitution tables via
/// `ttf-parser` to build an exact 95x95 bit matrix of printable ASCII pairs `(before, after)`
/// that can interact across a run boundary in a multi-glyph substitution rule.
///
/// Positioning tables (`GPOS`, `kern`, `kerx`) are intentionally ignored so kerning works
/// naturally across color changes without text jitter. Returns `None` when the platform does not
/// expose font tables, when the font carries legacy `mort`, Graphite `Silf`, or unsupported
/// `morx` tables, or when any substitution table cannot be parsed completely.
fn analyze_font_ascii_pairs(
    platform_text_system: &dyn PlatformTextSystem,
    font_id: FontId,
) -> Option<Arc<[u128; ASCII_PRINTABLE_COUNT]>> {
    if platform_text_system
        .font_table(font_id, FontTableTag(*b"mort"))
        .is_some()
        || platform_text_system
            .font_table(font_id, FontTableTag(*b"Silf"))
            .is_some()
    {
        return None;
    }

    let head = platform_text_system.font_table(font_id, FontTableTag(*b"head"))?;
    let hhea = platform_text_system.font_table(font_id, FontTableTag(*b"hhea"))?;
    let maxp = platform_text_system.font_table(font_id, FontTableTag(*b"maxp"))?;
    let cmap = platform_text_system.font_table(font_id, FontTableTag(*b"cmap"))?;
    let gdef = platform_text_system.font_table(font_id, FontTableTag(*b"GDEF"));
    let gsub = platform_text_system.font_table(font_id, FontTableTag(*b"GSUB"));
    let morx = platform_text_system.font_table(font_id, FontTableTag(*b"morx"));

    let morx_chain_counts = match morx.as_deref() {
        Some(morx_bytes) => Some(parse_morx_v2_chain_subtable_counts(morx_bytes)?),
        None => None,
    };

    let raw_tables = ttf_parser::RawFaceTables {
        head: &head,
        hhea: &hhea,
        maxp: &maxp,
        cmap: Some(&cmap),
        gdef: gdef.as_deref(),
        gsub: gsub.as_deref(),
        morx: morx.as_deref(),
        ..Default::default()
    };
    let face = ttf_parser::Face::from_raw_tables(raw_tables).ok()?;
    let tables = face.tables();
    if tables.cmap.is_none()
        || (gdef.is_some() && tables.gdef.is_none())
        || (gsub.is_some() && tables.gsub.is_none())
        || (morx.is_some() && tables.morx.is_none())
    {
        return None;
    }

    analyze_face_ascii_pairs(&face, morx_chain_counts.as_deref()).map(Arc::new)
}

/// Validates that a raw `morx` table uses version 2 (the version `ttf-parser` fully supports)
/// and extracts each chain's declared subtable count so we can reject silently truncated parses.
fn parse_morx_v2_chain_subtable_counts(data: &[u8]) -> Option<Vec<u32>> {
    if data.len() < 8 {
        return None;
    }
    let version = u16::from_be_bytes([data[0], data[1]]);
    if version != 2 {
        return None;
    }
    let chain_count = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
    let mut counts = Vec::with_capacity(chain_count.min(32));
    let mut offset = 8usize;
    for _ in 0..chain_count {
        let header = data.get(offset..offset.checked_add(16)?)?;
        let chain_len = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
        let subtables_count = u32::from_be_bytes([header[12], header[13], header[14], header[15]]);
        if chain_len < 16 {
            return None;
        }
        offset = offset.checked_add(chain_len)?;
        if offset > data.len() {
            return None;
        }
        counts.push(subtables_count);
    }
    Some(counts)
}

fn analyze_face_ascii_pairs(
    face: &ttf_parser::Face<'_>,
    morx_chain_counts: Option<&[u32]>,
) -> Option<[u128; ASCII_PRINTABLE_COUNT]> {
    let tables = face.tables();
    let mut analyzer = SubstitutionPairAnalyzer::new(face);

    if let Some(gsub) = tables.gsub {
        analyzer.propagate_gsub_closure(gsub)?;
        analyzer.record_gsub_pairs(gsub, tables.gdef)?;
    }

    if let Some(ref morx) = tables.morx {
        let expected_counts = morx_chain_counts?;
        analyzer.analyze_morx(morx, expected_counts)?;
    }

    Some(analyzer.pairs)
}

struct SubstitutionPairAnalyzer {
    glyph_to_ascii: FxHashMap<ttf_parser::GlyphId, u128>,
    pairs: [u128; ASCII_PRINTABLE_COUNT],
}

impl SubstitutionPairAnalyzer {
    fn new(face: &ttf_parser::Face<'_>) -> Self {
        let mut glyph_to_ascii: FxHashMap<ttf_parser::GlyphId, u128> = FxHashMap::default();
        let mut missing_mask = 0u128;
        for byte in ASCII_PRINTABLE_START..=ASCII_PRINTABLE_END {
            let bit = 1u128 << (byte - ASCII_PRINTABLE_START);
            if let Some(glyph_id) = face.glyph_index(byte as char)
                && glyph_id.0 != 0
            {
                *glyph_to_ascii.entry(glyph_id).or_insert(0) |= bit;
            } else {
                missing_mask |= bit;
            }
        }
        let mut analyzer = Self {
            glyph_to_ascii,
            pairs: [0; ASCII_PRINTABLE_COUNT],
        };
        // Characters missing from `cmap` trigger OS font fallback at runtime, so keep their
        // boundaries split.
        if missing_mask != 0 {
            analyzer.record_pair(missing_mask, ALL_PRINTABLE_ASCII_MASK, 0);
            analyzer.record_pair(ALL_PRINTABLE_ASCII_MASK, missing_mask, 0);
        }
        analyzer
    }

    fn glyph_mask(&self, glyph: ttf_parser::GlyphId) -> u128 {
        self.glyph_to_ascii.get(&glyph).copied().unwrap_or(0)
    }

    fn lookup_skipped(
        &self,
        flags: ttf_parser::opentype_layout::LookupFlags,
        gdef: Option<ttf_parser::gdef::Table<'_>>,
    ) -> u128 {
        let mark_filtered = flags.ignore_marks()
            || flags.mark_attachment_type() != 0
            || flags.use_mark_filtering_set();
        if !flags.ignore_base_glyphs() && !flags.ignore_ligatures() && !mark_filtered {
            return 0;
        }
        let Some(gdef) = gdef else {
            return if flags.ignore_base_glyphs() || flags.ignore_ligatures() {
                ALL_PRINTABLE_ASCII_MASK
            } else {
                0
            };
        };
        self.glyph_to_ascii
            .iter()
            .fold(0u128, |skipped, (&glyph, &mask)| {
                let is_skipped = match gdef.glyph_class(glyph) {
                    Some(ttf_parser::gdef::GlyphClass::Base) | None => flags.ignore_base_glyphs(),
                    Some(ttf_parser::gdef::GlyphClass::Ligature) => flags.ignore_ligatures(),
                    Some(ttf_parser::gdef::GlyphClass::Mark) => mark_filtered,
                    Some(ttf_parser::gdef::GlyphClass::Component) => false,
                };
                if is_skipped { skipped | mask } else { skipped }
            })
    }

    fn coverage_mask(&self, coverage: ttf_parser::opentype_layout::Coverage<'_>) -> u128 {
        self.glyph_to_ascii
            .iter()
            .fold(0u128, |mask, (&glyph, &bits)| {
                if coverage.get(glyph).is_some() {
                    mask | bits
                } else {
                    mask
                }
            })
    }

    fn class_mask(
        &self,
        classes: ttf_parser::opentype_layout::ClassDefinition<'_>,
        target: u16,
    ) -> u128 {
        self.glyph_to_ascii
            .iter()
            .fold(0u128, |mask, (&glyph, &bits)| {
                if classes.get(glyph) == target {
                    mask | bits
                } else {
                    mask
                }
            })
    }

    fn propagate(&mut self, destination: ttf_parser::GlyphId, mask: u128) -> bool {
        if mask == 0 {
            return false;
        }
        let entry = self.glyph_to_ascii.entry(destination).or_insert(0);
        let updated = *entry | mask;
        if updated != *entry {
            *entry = updated;
            true
        } else {
            false
        }
    }

    fn propagate_gsub_closure(
        &mut self,
        gsub: ttf_parser::opentype_layout::LayoutTable<'_>,
    ) -> Option<()> {
        use ttf_parser::{GlyphId, gsub::*};

        let mut snapshot = Vec::new();
        for _ in 0..64 {
            let mut changed = false;
            snapshot.clear();
            snapshot.extend(
                self.glyph_to_ascii
                    .iter()
                    .map(|(&glyph, &mask)| (glyph, mask)),
            );
            for lookup_index in 0..gsub.lookups.len() {
                let lookup = gsub.lookups.get(lookup_index)?;
                for subtable_index in 0..lookup.subtables.len() {
                    let subtable = lookup
                        .subtables
                        .get::<SubstitutionSubtable>(subtable_index)?;
                    match subtable {
                        SubstitutionSubtable::Single(single) => match single {
                            SingleSubstitution::Format1 { coverage, delta } => {
                                for &(glyph, mask) in &snapshot {
                                    if coverage.get(glyph).is_some() {
                                        let destination =
                                            GlyphId(glyph.0.wrapping_add(delta as u16));
                                        changed |= self.propagate(destination, mask);
                                    }
                                }
                            }
                            SingleSubstitution::Format2 {
                                coverage,
                                substitutes,
                            } => {
                                for &(glyph, mask) in &snapshot {
                                    if let Some(index) = coverage.get(glyph) {
                                        let destination = substitutes.get(index)?;
                                        changed |= self.propagate(destination, mask);
                                    }
                                }
                            }
                        },
                        SubstitutionSubtable::Multiple(multiple) => {
                            for &(glyph, mask) in &snapshot {
                                if let Some(index) = multiple.coverage.get(glyph) {
                                    let sequence = multiple.sequences.get(index)?;
                                    for destination in sequence.substitutes {
                                        changed |= self.propagate(destination, mask);
                                    }
                                }
                            }
                        }
                        SubstitutionSubtable::Alternate(alternate) => {
                            for &(glyph, mask) in &snapshot {
                                if let Some(index) = alternate.coverage.get(glyph) {
                                    let set = alternate.alternate_sets.get(index)?;
                                    for destination in set.alternates {
                                        changed |= self.propagate(destination, mask);
                                    }
                                }
                            }
                        }
                        SubstitutionSubtable::Ligature(subtable) => {
                            let mut first_masks: FxHashMap<u16, u128> = FxHashMap::default();
                            for &(glyph, mask) in &snapshot {
                                if let Some(index) = subtable.coverage.get(glyph) {
                                    subtable.ligature_sets.get(index)?;
                                    *first_masks.entry(index).or_insert(0) |= mask;
                                }
                            }
                            for set_index in 0..subtable.ligature_sets.len() {
                                let set = subtable.ligature_sets.get(set_index)?;
                                let first = first_masks.get(&set_index).copied().unwrap_or(0);
                                for ligature_index in 0..set.len() {
                                    let ligature = set.get(ligature_index)?;
                                    let combined = ligature
                                        .components
                                        .into_iter()
                                        .fold(first, |acc, component| {
                                            acc | self.glyph_mask(component)
                                        });
                                    changed |= self.propagate(ligature.glyph, combined);
                                }
                            }
                        }
                        SubstitutionSubtable::ReverseChainSingle(reverse) => {
                            for &(glyph, mask) in &snapshot {
                                if let Some(index) = reverse.coverage.get(glyph) {
                                    let destination = reverse.substitutes.get(index)?;
                                    changed |= self.propagate(destination, mask);
                                }
                            }
                        }
                        SubstitutionSubtable::Context(_)
                        | SubstitutionSubtable::ChainContext(_) => {}
                    }
                }
            }
            if !changed {
                return Some(());
            }
        }
        None
    }

    fn record_gsub_pairs(
        &mut self,
        gsub: ttf_parser::opentype_layout::LayoutTable<'_>,
        gdef: Option<ttf_parser::gdef::Table<'_>>,
    ) -> Option<()> {
        use ttf_parser::gsub::SubstitutionSubtable;

        for lookup_index in 0..gsub.lookups.len() {
            let lookup = gsub.lookups.get(lookup_index)?;
            let skipped = self.lookup_skipped(lookup.flags, gdef);
            for subtable_index in 0..lookup.subtables.len() {
                let subtable = lookup
                    .subtables
                    .get::<SubstitutionSubtable>(subtable_index)?;
                match subtable {
                    SubstitutionSubtable::Single(_)
                    | SubstitutionSubtable::Multiple(_)
                    | SubstitutionSubtable::Alternate(_) => {}
                    SubstitutionSubtable::Ligature(subtable) => {
                        let mut entries = Vec::new();
                        for (&glyph, &mask) in &self.glyph_to_ascii {
                            if let Some(index) = subtable.coverage.get(glyph) {
                                entries.push((mask, subtable.ligature_sets.get(index)?));
                            }
                        }
                        for (first_mask, set) in entries {
                            for ligature_index in 0..set.len() {
                                let ligature = set.get(ligature_index)?;
                                let mut sequence = vec![first_mask];
                                sequence.extend(
                                    ligature
                                        .components
                                        .into_iter()
                                        .map(|component| self.glyph_mask(component)),
                                );
                                self.record_sequence(&sequence, skipped);
                            }
                        }
                    }
                    SubstitutionSubtable::Context(context) => {
                        self.record_context(context, skipped)?;
                    }
                    SubstitutionSubtable::ChainContext(context) => {
                        self.record_chained_context(context, skipped)?;
                    }
                    SubstitutionSubtable::ReverseChainSingle(reverse) => {
                        let mut sequence = Vec::with_capacity(
                            usize::from(reverse.backtrack_coverages.len())
                                + 1
                                + usize::from(reverse.lookahead_coverages.len()),
                        );
                        for index in 0..reverse.backtrack_coverages.len() {
                            let coverage = reverse.backtrack_coverages.get(index)?;
                            sequence.push(self.coverage_mask(coverage));
                        }
                        sequence.reverse();
                        sequence.push(self.coverage_mask(reverse.coverage));
                        for index in 0..reverse.lookahead_coverages.len() {
                            let coverage = reverse.lookahead_coverages.get(index)?;
                            sequence.push(self.coverage_mask(coverage));
                        }
                        self.record_sequence(&sequence, skipped);
                    }
                }
            }
        }
        Some(())
    }

    fn mark_raw_pair(&mut self, left: u128, right: u128) {
        let right = right & ALL_PRINTABLE_ASCII_MASK;
        if right == 0 {
            return;
        }
        let mut remaining = left & ALL_PRINTABLE_ASCII_MASK;
        while remaining != 0 {
            self.pairs[remaining.trailing_zeros() as usize] |= right;
            remaining &= remaining - 1;
        }
    }

    fn record_pair(&mut self, left: u128, right: u128, skipped: u128) {
        self.mark_raw_pair(left, right);
        if skipped != 0 && left != 0 && right != 0 {
            self.mark_raw_pair(left, skipped);
            self.mark_raw_pair(skipped, right);
            self.mark_raw_pair(skipped, skipped);
        }
    }

    fn record_sequence(&mut self, sequence: &[u128], skipped: u128) {
        for window in sequence.windows(2) {
            self.record_pair(window[0], window[1], skipped);
        }
    }

    fn record_ordered_pair(&mut self, previous: u128, next: u128, is_backwards: bool) {
        if is_backwards {
            self.mark_raw_pair(next, previous);
        } else {
            self.mark_raw_pair(previous, next);
        }
    }

    fn record_context(
        &mut self,
        context: ttf_parser::opentype_layout::ContextLookup<'_>,
        skipped: u128,
    ) -> Option<()> {
        use ttf_parser::{GlyphId, opentype_layout::ContextLookup};

        match context {
            ContextLookup::Format1 { coverage, sets } => {
                let mut entries = Vec::new();
                for (&glyph, &mask) in &self.glyph_to_ascii {
                    if let Some(index) = coverage.get(glyph) {
                        entries.push((mask, sets.get(index)?));
                    }
                }
                for (first_mask, set) in entries {
                    for rule_index in 0..set.len() {
                        let rule = set.get(rule_index)?;
                        let mut sequence = vec![first_mask];
                        sequence.extend(
                            rule.input
                                .into_iter()
                                .map(|glyph| self.glyph_mask(GlyphId(glyph))),
                        );
                        self.record_sequence(&sequence, skipped);
                    }
                }
            }
            ContextLookup::Format2 {
                coverage,
                classes,
                sets,
            } => {
                // Index explicitly instead of `sets.into_iter()`: OpenType class 0 (and any unused
                // class) uses a NULL offset, which causes `LazyOffsetArray16`'s iterator to stop.
                let coverage_mask = self.coverage_mask(coverage);
                for first_class in 0..sets.len() {
                    let Some(set) = sets.get(first_class) else {
                        continue;
                    };
                    let first_mask = coverage_mask & self.class_mask(classes, first_class);
                    if first_mask == 0 {
                        continue;
                    }
                    for rule_index in 0..set.len() {
                        let rule = set.get(rule_index)?;
                        let mut sequence = vec![first_mask];
                        sequence.extend(
                            rule.input
                                .into_iter()
                                .map(|class| self.class_mask(classes, class)),
                        );
                        self.record_sequence(&sequence, skipped);
                    }
                }
            }
            ContextLookup::Format3 {
                coverage,
                coverages,
                ..
            } => {
                let mut sequence = Vec::with_capacity(1 + usize::from(coverages.len()));
                sequence.push(self.coverage_mask(coverage));
                for index in 0..coverages.len() {
                    let cov = coverages.get(index)?;
                    sequence.push(self.coverage_mask(cov));
                }
                self.record_sequence(&sequence, skipped);
            }
        }
        Some(())
    }

    fn record_chained_context(
        &mut self,
        chained: ttf_parser::opentype_layout::ChainedContextLookup<'_>,
        skipped: u128,
    ) -> Option<()> {
        use ttf_parser::{GlyphId, opentype_layout::ChainedContextLookup};

        match chained {
            ChainedContextLookup::Format1 { coverage, sets } => {
                let mut entries = Vec::new();
                for (&glyph, &mask) in &self.glyph_to_ascii {
                    if let Some(index) = coverage.get(glyph) {
                        entries.push((mask, sets.get(index)?));
                    }
                }
                for (first_mask, set) in entries {
                    for rule_index in 0..set.len() {
                        let rule = set.get(rule_index)?;
                        let mut sequence: Vec<_> = rule
                            .backtrack
                            .into_iter()
                            .map(|glyph| self.glyph_mask(GlyphId(glyph)))
                            .collect();
                        sequence.reverse();
                        sequence.push(first_mask);
                        sequence.extend(
                            rule.input
                                .into_iter()
                                .map(|glyph| self.glyph_mask(GlyphId(glyph))),
                        );
                        sequence.extend(
                            rule.lookahead
                                .into_iter()
                                .map(|glyph| self.glyph_mask(GlyphId(glyph))),
                        );
                        self.record_sequence(&sequence, skipped);
                    }
                }
            }
            ChainedContextLookup::Format2 {
                coverage,
                backtrack_classes,
                input_classes,
                lookahead_classes,
                sets,
            } => {
                // Index explicitly so NULL class-set offsets (commonly class 0) do not terminate
                // iteration early in `LazyOffsetArray16::into_iter()`.
                let coverage_mask = self.coverage_mask(coverage);
                for first_class in 0..sets.len() {
                    let Some(set) = sets.get(first_class) else {
                        continue;
                    };
                    let first_mask = coverage_mask & self.class_mask(input_classes, first_class);
                    if first_mask == 0 {
                        continue;
                    }
                    for rule_index in 0..set.len() {
                        let rule = set.get(rule_index)?;
                        let mut sequence: Vec<_> = rule
                            .backtrack
                            .into_iter()
                            .map(|class| self.class_mask(backtrack_classes, class))
                            .collect();
                        sequence.reverse();
                        sequence.push(first_mask);
                        sequence.extend(
                            rule.input
                                .into_iter()
                                .map(|class| self.class_mask(input_classes, class)),
                        );
                        sequence.extend(
                            rule.lookahead
                                .into_iter()
                                .map(|class| self.class_mask(lookahead_classes, class)),
                        );
                        self.record_sequence(&sequence, skipped);
                    }
                }
            }
            ChainedContextLookup::Format3 {
                coverage,
                backtrack_coverages,
                input_coverages,
                lookahead_coverages,
                ..
            } => {
                let mut sequence = Vec::with_capacity(
                    usize::from(backtrack_coverages.len())
                        + 1
                        + usize::from(input_coverages.len())
                        + usize::from(lookahead_coverages.len()),
                );
                for index in 0..backtrack_coverages.len() {
                    let cov = backtrack_coverages.get(index)?;
                    sequence.push(self.coverage_mask(cov));
                }
                sequence.reverse();
                sequence.push(self.coverage_mask(coverage));
                for index in 0..input_coverages.len() {
                    let cov = input_coverages.get(index)?;
                    sequence.push(self.coverage_mask(cov));
                }
                for index in 0..lookahead_coverages.len() {
                    let cov = lookahead_coverages.get(index)?;
                    sequence.push(self.coverage_mask(cov));
                }
                self.record_sequence(&sequence, skipped);
            }
        }
        Some(())
    }

    fn analyze_morx(
        &mut self,
        morx: &ttf_parser::morx::Table<'_>,
        expected_chain_counts: &[u32],
    ) -> Option<()> {
        use ttf_parser::{GlyphId, morx::SubtableKind};

        let mut chains_seen = 0usize;
        for chain in morx.chains {
            let expected_subtables = *expected_chain_counts.get(chains_seen)?;
            chains_seen += 1;

            let mut subtables_seen = 0u32;
            for subtable in chain.subtables {
                subtables_seen += 1;
                if subtable.coverage.is_vertical() && !subtable.coverage.is_all_directions() {
                    continue;
                }
                let is_backwards = subtable.coverage.is_backwards();
                match subtable.kind {
                    SubtableKind::NonContextual(lookup) => {
                        let snapshot: Vec<_> = self
                            .glyph_to_ascii
                            .iter()
                            .map(|(&glyph, &mask)| (glyph, mask))
                            .collect();
                        for (glyph, mask) in snapshot {
                            if let Some(destination) = lookup.value(glyph)
                                && destination != 0xFFFF
                            {
                                self.propagate(GlyphId(destination), mask);
                            }
                        }
                    }
                    SubtableKind::Rearrangement(table) => {
                        const MARK_FIRST: u16 = 0x8000;
                        const MARK_LAST: u16 = 0x2000;
                        const VERB: u16 = 0x000F;
                        self.analyze_morx_state_table(
                            &table,
                            is_backwards,
                            |_, _| true,
                            |entry| entry.flags & MARK_FIRST != 0,
                            |entry, has_mark| {
                                entry.flags & VERB != 0
                                    || (has_mark && entry.flags & MARK_LAST != 0)
                            },
                            |entry| entry.flags & (MARK_LAST | VERB) != 0,
                            |_, _, _, _| Some(()),
                        )?;
                    }
                    SubtableKind::Contextual(subtable) => {
                        const SET_MARK: u16 = 0x8000;
                        let mut current_lookups: FxHashMap<u16, Vec<(u16, u128)>> =
                            FxHashMap::default();
                        let mut mark_lookups: FxHashSet<u16> = FxHashSet::default();
                        self.analyze_morx_state_table(
                            &subtable.state,
                            is_backwards,
                            |left, right| {
                                left.mark_index == right.mark_index
                                    && left.current_index == right.current_index
                            },
                            |entry| entry.flags & SET_MARK != 0,
                            |entry, has_mark| {
                                (has_mark && entry.extra.mark_index != 0xFFFF)
                                    || entry.extra.current_index != 0xFFFF
                            },
                            |entry| entry.extra.mark_index != 0xFFFF,
                            |entry, class_id, mask, is_end_of_text| {
                                if entry.extra.mark_index != 0xFFFF {
                                    mark_lookups.insert(entry.extra.mark_index);
                                }
                                if !is_end_of_text && entry.extra.current_index != 0xFFFF {
                                    current_lookups
                                        .entry(entry.extra.current_index)
                                        .or_default()
                                        .push((class_id, mask));
                                }
                                Some(())
                            },
                        )?;
                        let snapshot: Vec<_> = self
                            .glyph_to_ascii
                            .iter()
                            .map(|(&glyph, &mask)| (glyph, mask))
                            .collect();
                        for (lookup_index, _) in current_lookups {
                            let lookup = subtable.lookup(u32::from(lookup_index))?;
                            for &(glyph, mask) in &snapshot {
                                if let Some(destination) = lookup.value(glyph)
                                    && destination != 0xFFFF
                                {
                                    self.propagate(GlyphId(destination), mask);
                                }
                            }
                        }
                        for lookup_index in mark_lookups {
                            let lookup = subtable.lookup(u32::from(lookup_index))?;
                            for &(glyph, mask) in &snapshot {
                                if let Some(destination) = lookup.value(glyph)
                                    && destination != 0xFFFF
                                {
                                    self.propagate(GlyphId(destination), mask);
                                }
                            }
                        }
                    }
                    SubtableKind::Ligature(subtable) => {
                        const SET_COMPONENT: u16 = 0x8000;
                        const PERFORM_ACTION: u16 = 0x2000;
                        let mut pushed_classes: FxHashSet<u16> = FxHashSet::default();
                        let mut action_entries: Vec<(u16, u16, bool)> = Vec::new();
                        self.analyze_morx_state_table(
                            &subtable.state,
                            is_backwards,
                            |left, right| left == right,
                            |entry| entry.flags & SET_COMPONENT != 0,
                            |entry, has_mark| has_mark && entry.flags & PERFORM_ACTION != 0,
                            |entry| entry.flags & PERFORM_ACTION != 0,
                            |entry, class_id, _, is_end_of_text| {
                                if !is_end_of_text && entry.flags & SET_COMPONENT != 0 {
                                    pushed_classes.insert(class_id);
                                }
                                if entry.flags & PERFORM_ACTION != 0 {
                                    action_entries.push((
                                        entry.extra,
                                        class_id,
                                        !is_end_of_text && entry.flags & SET_COMPONENT != 0,
                                    ));
                                }
                                Some(())
                            },
                        )?;
                        self.propagate_morx_ligature_outputs(
                            &subtable,
                            &pushed_classes,
                            &action_entries,
                        );
                    }
                    SubtableKind::Insertion(subtable) => {
                        const SET_MARK: u16 = 0x8000;
                        const CURRENT_INSERT_COUNT_MASK: u16 = 0x03E0;
                        const MARKED_INSERT_COUNT_MASK: u16 = 0x001F;
                        let mut insertions: Vec<(u16, u16, u128)> = Vec::new();
                        self.analyze_morx_state_table(
                            &subtable.state,
                            is_backwards,
                            |left, right| {
                                left.current_insert_index == right.current_insert_index
                                    && left.marked_insert_index == right.marked_insert_index
                            },
                            |entry| entry.flags & SET_MARK != 0,
                            |entry, has_mark| {
                                (has_mark && entry.extra.marked_insert_index != 0xFFFF)
                                    || entry.extra.current_insert_index != 0xFFFF
                            },
                            |entry| entry.extra.marked_insert_index != 0xFFFF,
                            |entry, _, mask, _| {
                                if entry.extra.current_insert_index != 0xFFFF {
                                    let count = (entry.flags & CURRENT_INSERT_COUNT_MASK) >> 5;
                                    insertions.push((
                                        entry.extra.current_insert_index,
                                        count,
                                        mask,
                                    ));
                                }
                                if entry.extra.marked_insert_index != 0xFFFF {
                                    let count = entry.flags & MARKED_INSERT_COUNT_MASK;
                                    insertions.push((
                                        entry.extra.marked_insert_index,
                                        count,
                                        ALL_PRINTABLE_ASCII_MASK,
                                    ));
                                }
                                Some(())
                            },
                        )?;
                        for (start_index, count, mask) in insertions {
                            for offset in 0..count {
                                if let Some(glyph) = subtable
                                    .glyphs
                                    .get(u32::from(start_index) + u32::from(offset))
                                {
                                    self.propagate(glyph, mask);
                                }
                            }
                        }
                    }
                }
            }
            if subtables_seen != expected_subtables {
                return None;
            }
        }
        if chains_seen != expected_chain_counts.len() {
            return None;
        }
        Some(())
    }

    /// Abstractly interprets an Apple AAT `morx` extended state table starting from `START_OF_TEXT`
    /// (state 0) over all glyph classes reachable from printable ASCII.
    ///
    /// A boundary `before | after` is safe to merge only when `before` leaves the machine in the
    /// clean idle state `(0, false)`, or when `after` transitions back to idle with the exact same
    /// no-op behavior as starting fresh from state 0 (and `END_OF_TEXT` has no pending action).
    fn analyze_morx_state_table<T: ttf_parser::FromData + Copy>(
        &mut self,
        table: &ttf_parser::apple_layout::ExtendedStateTable<'_, T>,
        is_backwards: bool,
        extra_eq: impl Fn(T, T) -> bool,
        sets_mark: impl Fn(ttf_parser::apple_layout::GenericStateEntry<T>) -> bool,
        has_action: impl Fn(ttf_parser::apple_layout::GenericStateEntry<T>, bool) -> bool,
        reads_mark: impl Fn(ttf_parser::apple_layout::GenericStateEntry<T>) -> bool,
        mut on_entry: impl FnMut(
            ttf_parser::apple_layout::GenericStateEntry<T>,
            u16,
            u128,
            bool,
        ) -> Option<()>,
    ) -> Option<()> {
        const END_OF_TEXT_CLASS: u16 = 0;
        const OUT_OF_BOUNDS_CLASS: u16 = 1;
        const DONT_ADVANCE: u16 = 0x4000;
        const MAX_DONT_ADVANCE_STEPS: usize = 16;

        let mut class_masks: FxHashMap<u16, u128> = FxHashMap::default();
        for (&glyph, &mask) in &self.glyph_to_ascii {
            let class_id = table.class(glyph).unwrap_or(OUT_OF_BOUNDS_CLASS);
            *class_masks.entry(class_id).or_insert(0) |= mask;
        }
        let classes: Vec<(u16, u128)> = class_masks.into_iter().collect();

        // Check whether returning to state 0 without setting a mark could still allow a later
        // transition to read an older mark.
        let mut zero_preserves_mark = reads_mark(table.entry(0, END_OF_TEXT_CLASS)?);
        let mut idle_entries: FxHashMap<u16, ttf_parser::apple_layout::GenericStateEntry<T>> =
            FxHashMap::default();
        for &(class_id, _) in &classes {
            let entry = table.entry(0, class_id)?;
            if reads_mark(entry) || (entry.new_state != 0 && !sets_mark(entry)) {
                zero_preserves_mark = true;
            }
            idle_entries.insert(class_id, entry);
        }

        let step_transition = |start_state: u16,
                               start_marked: bool,
                               class_id: u16,
                               mask: u128,
                               on_entry: &mut dyn FnMut(
            ttf_parser::apple_layout::GenericStateEntry<T>,
            u16,
            u128,
            bool,
        ) -> Option<()>|
         -> Option<(
            u16,
            bool,
            bool,
            ttf_parser::apple_layout::GenericStateEntry<T>,
        )> {
            let first_entry = table.entry(start_state, class_id)?;
            let mut current_state = start_state;
            let mut current_marked = start_marked;
            let mut any_action = false;

            for _ in 0..MAX_DONT_ADVANCE_STEPS {
                let entry = table.entry(current_state, class_id)?;
                let entry_sets_mark = sets_mark(entry);
                let next_marked = if entry_sets_mark {
                    true
                } else if entry.new_state == 0 && !zero_preserves_mark {
                    false
                } else {
                    current_marked
                };
                if has_action(entry, next_marked) {
                    any_action = true;
                }
                on_entry(entry, class_id, mask, false)?;
                current_state = entry.new_state;
                current_marked = next_marked;
                if entry.flags & DONT_ADVANCE == 0 {
                    return Some((current_state, current_marked, any_action, first_entry));
                }
            }
            None
        };

        let mut state_masks: FxHashMap<(u16, bool), u128> = FxHashMap::default();
        let mut worklist: VecDeque<(u16, bool)> = VecDeque::new();
        let enqueue = |state_masks: &mut FxHashMap<(u16, bool), u128>,
                       worklist: &mut VecDeque<(u16, bool)>,
                       state: u16,
                       has_mark: bool,
                       mask: u128| {
            if (state == 0 && !has_mark) || mask == 0 {
                return;
            }
            let entry = state_masks.entry((state, has_mark)).or_insert(0);
            let updated = *entry | mask;
            if updated != *entry {
                *entry = updated;
                worklist.push_back((state, has_mark));
            }
        };

        for &(class_id, mask) in &classes {
            let (next_state, next_marked, _, _) =
                step_transition(0, false, class_id, mask, &mut on_entry)?;
            enqueue(
                &mut state_masks,
                &mut worklist,
                next_state,
                next_marked,
                mask,
            );
        }

        let mut iterations = 0usize;
        while let Some((state, has_mark)) = worklist.pop_front() {
            iterations += 1;
            if iterations > 4096 {
                return None;
            }
            let Some(&previous_mask) = state_masks.get(&(state, has_mark)) else {
                continue;
            };

            let end_of_text_entry = table.entry(state, END_OF_TEXT_CLASS)?;
            on_entry(end_of_text_entry, END_OF_TEXT_CLASS, previous_mask, true)?;
            if has_action(end_of_text_entry, has_mark) {
                self.record_ordered_pair(previous_mask, ALL_PRINTABLE_ASCII_MASK, is_backwards);
            }

            for &(class_id, next_mask) in &classes {
                let (next_state, next_marked, any_action, first_entry) =
                    step_transition(state, has_mark, class_id, next_mask, &mut on_entry)?;
                // AAT state tables abort a partial match by jumping to state 0 with `DONT_ADVANCE`
                // and no action, replaying the current glyph from clean idle state 0.
                let is_pure_reset_replay = first_entry.new_state == 0
                    && !zero_preserves_mark
                    && first_entry.flags == DONT_ADVANCE
                    && !sets_mark(first_entry)
                    && !has_action(first_entry, has_mark);
                if !is_pure_reset_replay {
                    let idle_entry = idle_entries[&class_id];
                    let differs_from_idle = first_entry.new_state != idle_entry.new_state
                        || first_entry.flags != idle_entry.flags
                        || !extra_eq(first_entry.extra, idle_entry.extra);
                    let carries_previous_state =
                        (next_state != 0 || next_marked) && !sets_mark(first_entry);
                    if any_action || differs_from_idle || carries_previous_state {
                        self.record_ordered_pair(previous_mask, next_mask, is_backwards);
                    }
                }
                enqueue(
                    &mut state_masks,
                    &mut worklist,
                    next_state,
                    next_marked,
                    next_mask,
                );
            }
        }

        Some(())
    }

    fn propagate_morx_ligature_outputs(
        &mut self,
        subtable: &ttf_parser::morx::LigatureSubtable<'_>,
        pushed_classes: &FxHashSet<u16>,
        action_entries: &[(u16, u16, bool)],
    ) {
        const OUT_OF_BOUNDS_CLASS: u16 = 1;
        const LIG_ACTION_LAST: u32 = 0x8000_0000;
        const LIG_ACTION_STORE: u32 = 0x4000_0000;
        const LIG_ACTION_OFFSET: u32 = 0x3FFF_FFFF;

        if action_entries.is_empty() {
            return;
        }

        let mut glyphs_by_class: FxHashMap<u16, Vec<(ttf_parser::GlyphId, u128)>> =
            FxHashMap::default();
        let mut pushed_glyphs: Vec<(ttf_parser::GlyphId, u128)> = Vec::new();
        for (&glyph, &mask) in &self.glyph_to_ascii {
            let class_id = subtable.state.class(glyph).unwrap_or(OUT_OF_BOUNDS_CLASS);
            glyphs_by_class
                .entry(class_id)
                .or_default()
                .push((glyph, mask));
            if pushed_classes.contains(&class_id) {
                pushed_glyphs.push((glyph, mask));
            }
        }

        for &(action_start, trigger_class, trigger_pushes) in action_entries {
            let mut sums: FxHashMap<u16, u128> = FxHashMap::default();
            sums.insert(0, 0);

            for step in 0..8u32 {
                let Some(action) = subtable
                    .ligature_actions
                    .get(u32::from(action_start) + step)
                else {
                    break;
                };
                // Sign-extend the 30-bit component table offset.
                let offset = (((action & LIG_ACTION_OFFSET) as i32) << 2) >> 2;
                let candidates = if step == 0 && trigger_pushes {
                    glyphs_by_class
                        .get(&trigger_class)
                        .map(Vec::as_slice)
                        .unwrap_or(&[])
                } else {
                    pushed_glyphs.as_slice()
                };

                let mut next_sums: FxHashMap<u16, u128> = FxHashMap::default();
                for &(glyph, glyph_mask) in candidates {
                    let Some(component_index) = i32::from(glyph.0)
                        .checked_add(offset)
                        .and_then(|index| u32::try_from(index).ok())
                    else {
                        continue;
                    };
                    let Some(component_delta) = subtable.components.get(component_index) else {
                        continue;
                    };
                    for (&previous_index, &previous_mask) in &sums {
                        let combined_index = previous_index.wrapping_add(component_delta);
                        *next_sums.entry(combined_index).or_insert(0) |= previous_mask | glyph_mask;
                    }
                }
                sums = next_sums;

                if action & (LIG_ACTION_STORE | LIG_ACTION_LAST) != 0 {
                    for (&ligature_index, &mask) in &sums {
                        if let Some(ligature_glyph) =
                            subtable.ligatures.get(u32::from(ligature_index))
                        {
                            self.propagate(ligature_glyph, mask);
                        }
                    }
                }
                if action & LIG_ACTION_LAST != 0 || sums.is_empty() {
                    break;
                }
            }
        }
    }
}

pub(super) fn is_printable_ascii_boundary(text: &str, offset: usize) -> bool {
    let bytes = text.as_bytes();
    offset > 0
        && offset < bytes.len()
        && (ASCII_PRINTABLE_START..=ASCII_PRINTABLE_END).contains(&bytes[offset - 1])
        && (ASCII_PRINTABLE_START..=ASCII_PRINTABLE_END).contains(&bytes[offset])
}

/// Whether `offset` (already verified as a printable ASCII boundary) can be merged across a
/// decoration change under `policy` without triggering any cross-boundary glyph substitution.
pub(super) fn can_merge_runs_at(text: &str, offset: usize, policy: &RunMergePolicy) -> bool {
    let bytes = text.as_bytes();
    let before = bytes[offset - 1];
    let after = bytes[offset];
    match policy {
        RunMergePolicy::None => false,
        RunMergePolicy::ExactAsciiPairs(pairs) => {
            (pairs[(before - ASCII_PRINTABLE_START) as usize] >> (after - ASCII_PRINTABLE_START))
                & 1
                == 0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_system::font_resolution_tests::StubTextSystem;

    #[test]
    fn opentype_table_analysis_splits_substitutions_and_merges_kerning_and_inert_pairs() {
        let lilex_face = ttf_parser::Face::parse(
            include_bytes!("../../../../assets/fonts/lilex/Lilex-Regular.ttf"),
            0,
        )
        .unwrap();
        let lilex_policy = RunMergePolicy::ExactAsciiPairs(Arc::new(
            analyze_face_ascii_pairs(&lilex_face, None).unwrap(),
        ));
        let can_merge = |policy: &RunMergePolicy, text: &str, offset: usize| {
            is_printable_ascii_boundary(text, offset) && can_merge_runs_at(text, offset, policy)
        };

        assert!(can_merge(&lilex_policy, "Vec::with_capacity", 3)); // c | :
        assert!(!can_merge(&lilex_policy, "Vec::with_capacity", 4)); // : | :
        assert!(can_merge(&lilex_policy, "Vec::with_capacity", 5)); // : | w
        assert!(can_merge(&lilex_policy, "foo(bar);", 3)); // o | (
        assert!(can_merge(&lilex_policy, "foo(bar);", 4)); // ( | b
        assert!(can_merge(&lilex_policy, "foo(bar);", 8)); // ) | ;
        assert!(!can_merge(&lilex_policy, "0xFF", 1)); // 0 | x
        assert!(!can_merge(&lilex_policy, "0xFF", 2)); // x | F
        assert!(can_merge(&lilex_policy, "0xFF", 3)); // F | F
        assert!(!can_merge(&lilex_policy, "10:20", 2)); // 0 | :
        assert!(!can_merge(&lilex_policy, "10:20", 3)); // : | 2
        assert!(!can_merge(&lilex_policy, "a->b", 2)); // - | >
        assert!(!can_merge(&lilex_policy, "a===b", 2)); // = | =
        assert!(can_merge(&lilex_policy, "a b", 1)); // a | space
        assert!(can_merge(&lilex_policy, "a b", 2)); // space | b

        let plex_face = ttf_parser::Face::parse(
            include_bytes!("../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"),
            0,
        )
        .unwrap();
        let plex_policy = RunMergePolicy::ExactAsciiPairs(Arc::new(
            analyze_face_ascii_pairs(&plex_face, None).unwrap(),
        ));
        assert!(can_merge(&plex_policy, "a b", 1));
        assert!(can_merge(&plex_policy, "a b", 2));
        assert!(can_merge(&plex_policy, "AV", 1)); // GPOS kerning pair merges across colors
        assert!(!can_merge(&plex_policy, "fi", 1)); // GSUB ligature stays split
        assert!(can_merge(&plex_policy, "foo(bar)", 4));
    }

    #[test]
    fn opentype_format2_contextual_rules_with_null_class_zero_are_not_skipped() {
        let plex_bytes =
            include_bytes!("../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");
        let plex_face = ttf_parser::Face::parse(plex_bytes, 0).unwrap();
        let glyph_a = plex_face.glyph_index('a').unwrap().0;
        let glyph_b = plex_face.glyph_index('b').unwrap().0;
        let glyph_w = plex_face.glyph_index('w').unwrap().0;
        let glyph_x = plex_face.glyph_index('x').unwrap().0;
        let glyph_y = plex_face.glyph_index('y').unwrap().0;

        let push_u16 = |buf: &mut Vec<u8>, value: u16| buf.extend_from_slice(&value.to_be_bytes());

        // Build a ContextLookup::Format2 subtable: coverage = [glyph_a], classes = {a: 1, b: 2},
        // sets = [NULL (class 0), rule_set_for_class_1 ([input class 2])].
        let mut context_subtable = Vec::new();
        let cov_offset = 12u16;
        let class_offset = 18u16;
        let set_offset = 30u16;
        push_u16(&mut context_subtable, 2); // format 2
        push_u16(&mut context_subtable, cov_offset);
        push_u16(&mut context_subtable, class_offset);
        push_u16(&mut context_subtable, 2); // class_set_count = 2 (class 0 = NULL, class 1 = set)
        push_u16(&mut context_subtable, 0); // sets[0] = NULL
        push_u16(&mut context_subtable, set_offset); // sets[1]
        debug_assert_eq!(context_subtable.len(), cov_offset as usize);
        // Coverage Format 1: [glyph_a]
        push_u16(&mut context_subtable, 1);
        push_u16(&mut context_subtable, 1);
        push_u16(&mut context_subtable, glyph_a);
        debug_assert_eq!(context_subtable.len(), class_offset as usize);
        // ClassDef Format 2 (sorted ranges)
        let mut class_ranges = [(glyph_a, 1u16), (glyph_b, 2u16)];
        class_ranges.sort_by_key(|&(glyph, _)| glyph);
        push_u16(&mut context_subtable, 2);
        push_u16(&mut context_subtable, 2);
        for (glyph, class_id) in class_ranges {
            push_u16(&mut context_subtable, glyph);
            push_u16(&mut context_subtable, glyph);
            push_u16(&mut context_subtable, class_id);
        }
        // ClassDef Format 2 is 4 + 2*6 = 16 bytes -> set_offset is 18 + 16 = 34.
        let actual_set_offset = context_subtable.len() as u16;
        context_subtable[10..12].copy_from_slice(&actual_set_offset.to_be_bytes());
        // ClassSequenceRuleSet: 1 rule at relative offset 4
        push_u16(&mut context_subtable, 1);
        push_u16(&mut context_subtable, 4);
        // ClassSequenceRule: glyph_count = 2 (1 extra input class = 2), lookup_count = 0
        push_u16(&mut context_subtable, 2);
        push_u16(&mut context_subtable, 0);
        push_u16(&mut context_subtable, 2);

        // Build a ChainedContextLookup::Format2 subtable: backtrack [w:1], input [x:1],
        // lookahead [y:1], with sets[0] = NULL and sets[1] = rule.
        let mut chained_subtable = Vec::new();
        push_u16(&mut chained_subtable, 2); // format 2
        let chained_cov_pos = chained_subtable.len();
        push_u16(&mut chained_subtable, 0); // coverage offset
        let chained_bt_pos = chained_subtable.len();
        push_u16(&mut chained_subtable, 0); // backtrack class def offset
        let chained_in_pos = chained_subtable.len();
        push_u16(&mut chained_subtable, 0); // input class def offset
        let chained_la_pos = chained_subtable.len();
        push_u16(&mut chained_subtable, 0); // lookahead class def offset
        push_u16(&mut chained_subtable, 2); // class_set_count = 2
        push_u16(&mut chained_subtable, 0); // sets[0] = NULL
        let chained_set_pos = chained_subtable.len();
        push_u16(&mut chained_subtable, 0); // sets[1]

        let patch_u16 = |buf: &mut [u8], pos: usize, value: u16| {
            buf[pos..pos + 2].copy_from_slice(&value.to_be_bytes());
        };
        let off = chained_subtable.len() as u16;
        patch_u16(&mut chained_subtable, chained_cov_pos, off);
        push_u16(&mut chained_subtable, 1);
        push_u16(&mut chained_subtable, 1);
        push_u16(&mut chained_subtable, glyph_x);

        let write_single_class = |buf: &mut Vec<u8>, glyph: u16| -> u16 {
            let offset = buf.len() as u16;
            push_u16(buf, 2); // Format 2
            push_u16(buf, 1); // 1 range
            push_u16(buf, glyph);
            push_u16(buf, glyph);
            push_u16(buf, 1);
            offset
        };
        let off = write_single_class(&mut chained_subtable, glyph_w);
        patch_u16(&mut chained_subtable, chained_bt_pos, off);
        let off = write_single_class(&mut chained_subtable, glyph_x);
        patch_u16(&mut chained_subtable, chained_in_pos, off);
        let off = write_single_class(&mut chained_subtable, glyph_y);
        patch_u16(&mut chained_subtable, chained_la_pos, off);

        let off = chained_subtable.len() as u16;
        patch_u16(&mut chained_subtable, chained_set_pos, off);
        push_u16(&mut chained_subtable, 1); // 1 rule
        push_u16(&mut chained_subtable, 4); // relative offset
        // ChainedClassSequenceRule: backtrack=[1], input=[], lookahead=[1], lookups=[]
        push_u16(&mut chained_subtable, 1);
        push_u16(&mut chained_subtable, 1);
        push_u16(&mut chained_subtable, 1); // input glyph count = 1 (0 trailing)
        push_u16(&mut chained_subtable, 1);
        push_u16(&mut chained_subtable, 1);
        push_u16(&mut chained_subtable, 0);

        // Wrap both lookups in a minimal GSUB v1.0 table.
        let mut gsub = Vec::new();
        push_u16(&mut gsub, 1); // major
        push_u16(&mut gsub, 0); // minor
        push_u16(&mut gsub, 10); // ScriptList offset (empty)
        push_u16(&mut gsub, 12); // FeatureList offset (empty)
        push_u16(&mut gsub, 14); // LookupList offset
        push_u16(&mut gsub, 0); // ScriptList count
        push_u16(&mut gsub, 0); // FeatureList count
        let lookup_list_start = gsub.len();
        push_u16(&mut gsub, 2); // 2 lookups
        let lookup0_off_pos = gsub.len();
        push_u16(&mut gsub, 0);
        let lookup1_off_pos = gsub.len();
        push_u16(&mut gsub, 0);

        let lookup0_start = gsub.len();
        patch_u16(
            &mut gsub,
            lookup0_off_pos,
            (lookup0_start - lookup_list_start) as u16,
        );
        push_u16(&mut gsub, 5); // LookupType 5 (Context)
        push_u16(&mut gsub, 0); // LookupFlag
        push_u16(&mut gsub, 1); // subtable count
        push_u16(&mut gsub, 8); // subtable offset relative to lookup
        gsub.extend_from_slice(&context_subtable);

        let lookup1_start = gsub.len();
        patch_u16(
            &mut gsub,
            lookup1_off_pos,
            (lookup1_start - lookup_list_start) as u16,
        );
        push_u16(&mut gsub, 6); // LookupType 6 (ChainedContext)
        push_u16(&mut gsub, 0); // LookupFlag
        push_u16(&mut gsub, 1); // subtable count
        push_u16(&mut gsub, 8); // subtable offset relative to lookup
        gsub.extend_from_slice(&chained_subtable);

        let mut platform = StubTextSystem::new();
        platform.font_data = Some(plex_bytes);
        platform.set_override_table(FontTableTag(*b"GSUB"), gsub);

        let policy = compute_run_merge_policy(&platform, FontId(1));
        assert!(matches!(policy, RunMergePolicy::ExactAsciiPairs(_)));
        assert!(!can_merge_runs_at("ab", 1, &policy));
        assert!(!can_merge_runs_at("wxy", 1, &policy));
        assert!(!can_merge_runs_at("wxy", 2, &policy));
        assert!(can_merge_runs_at("ac", 1, &policy));
    }

    #[test]
    fn policy_falls_back_to_none_for_legacy_mort_silf_and_unsupported_morx_versions() {
        let lilex = include_bytes!("../../../../assets/fonts/lilex/Lilex-Regular.ttf");
        let mut platform = StubTextSystem::new();
        platform.font_data = Some(lilex);
        assert!(matches!(
            compute_run_merge_policy(&platform, FontId(1)),
            RunMergePolicy::ExactAsciiPairs(_)
        ));

        for (tag, payload) in [
            (FontTableTag(*b"mort"), vec![0; 8]),
            (FontTableTag(*b"Silf"), vec![0; 8]),
            (FontTableTag(*b"morx"), vec![0, 3, 0, 0, 0, 0, 0, 0]), // morx v3 unsupported by ttf-parser
        ] {
            platform.clear_override_tables();
            platform.set_override_table(tag, payload);
            assert_eq!(
                compute_run_merge_policy(&platform, FontId(1)),
                RunMergePolicy::None,
                "expected fallback to None for {:?}",
                std::str::from_utf8(&tag.0)
            );
        }
    }
}
