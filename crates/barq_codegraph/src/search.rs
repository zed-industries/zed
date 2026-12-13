use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const EMBEDDING_DIMS: usize = 128;
const RRF_K: f64 = 60.0;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompressionLevel {
    L0FullBody,
    L1Signature,
    L2FileGroup,
    L3DirectoryMap,
}

#[derive(Debug, Clone)]
pub struct SearchCandidate {
    pub id: String,
    pub file_path: String,
    pub name: String,
    pub signature: String,
    pub body: String,
    pub embedding: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HybridHit {
    pub symbol_id: String,
    pub file_path: String,
    pub name: String,
    pub level: CompressionLevel,
    pub rrf_score: f64,
    pub rendered: String,
    pub estimated_tokens: usize,
}

pub fn embed_text(text: &str) -> Vec<f32> {
    let mut vec = vec![0.0f32; EMBEDDING_DIMS];
    for raw_token in text.split(|ch: char| !ch.is_alphanumeric()) {
        if raw_token.len() < 2 {
            continue;
        }
        let lower = raw_token.to_ascii_lowercase();
        let parts = split_identifier_parts(&lower);
        for part in parts {
            let idx = fnv1a_hash(part.as_bytes()) as usize % EMBEDDING_DIMS;
            vec[idx] += 1.0;
        }
    }

    let norm: f32 = vec.iter().map(|value| value * value).sum::<f32>().sqrt();
    if norm > 0.0 {
        for value in &mut vec {
            *value /= norm;
        }
    }
    vec
}

pub fn encode_embedding(text: &str) -> Vec<u8> {
    let vec = embed_text(text);
    let mut bytes = Vec::with_capacity(vec.len() * 4);
    for value in vec {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

pub fn decode_embedding(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect()
}

pub fn cosine_similarity(left: &[f32], right: &[f32]) -> f64 {
    left.iter()
        .zip(right.iter())
        .map(|(a, b)| f64::from(*a) * f64::from(*b))
        .sum()
}

pub fn fuse_and_compress(
    query: &str,
    bm25_ranks: &BTreeMap<String, usize>,
    candidates: &[SearchCandidate],
    limit: usize,
    token_budget: usize,
    preferred_level: CompressionLevel,
) -> Vec<HybridHit> {
    let query_vec = embed_text(query);
    let mut vector_scored: Vec<(usize, f64)> = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| (index, cosine_similarity(&query_vec, &candidate.embedding)))
        .collect();
    vector_scored.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut vector_ranks = BTreeMap::new();
    for (rank_zero, (candidate_idx, score)) in vector_scored.iter().enumerate() {
        if *score > 0.0 {
            vector_ranks.insert(candidates[*candidate_idx].id.as_str(), rank_zero + 1);
        }
    }

    let mut fused: Vec<(usize, f64)> = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let mut rrf_score = 0.0;
        if let Some(bm25_rank) = bm25_ranks.get(&candidate.id) {
            rrf_score += 1.0 / (RRF_K + *bm25_rank as f64);
        }
        if let Some(vec_rank) = vector_ranks.get(candidate.id.as_str()) {
            rrf_score += 1.0 / (RRF_K + *vec_rank as f64);
        }
        if rrf_score > 0.0 {
            fused.push((index, rrf_score));
        }
    }

    fused.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut results = Vec::new();
    let mut used_tokens = 0usize;
    for (candidate_idx, rrf_score) in fused.into_iter().take(limit) {
        let candidate = &candidates[candidate_idx];
        let remaining = token_budget.saturating_sub(used_tokens);
        if remaining == 0 {
            break;
        }
        let (level, rendered) = render_within_budget(candidate, preferred_level, remaining);
        let estimated_tokens = rendered.len().div_ceil(4);
        if used_tokens + estimated_tokens > token_budget && !results.is_empty() {
            break;
        }
        used_tokens += estimated_tokens;
        results.push(HybridHit {
            symbol_id: candidate.id.clone(),
            file_path: candidate.file_path.clone(),
            name: candidate.name.clone(),
            level,
            rrf_score,
            rendered,
            estimated_tokens,
        });
    }
    results
}

fn render_within_budget(
    candidate: &SearchCandidate,
    preferred: CompressionLevel,
    remaining_tokens: usize,
) -> (CompressionLevel, String) {
    let levels = match preferred {
        CompressionLevel::L0FullBody => [
            CompressionLevel::L0FullBody,
            CompressionLevel::L1Signature,
            CompressionLevel::L2FileGroup,
            CompressionLevel::L3DirectoryMap,
        ],
        CompressionLevel::L1Signature => [
            CompressionLevel::L1Signature,
            CompressionLevel::L2FileGroup,
            CompressionLevel::L3DirectoryMap,
            CompressionLevel::L3DirectoryMap,
        ],
        CompressionLevel::L2FileGroup => [
            CompressionLevel::L2FileGroup,
            CompressionLevel::L3DirectoryMap,
            CompressionLevel::L3DirectoryMap,
            CompressionLevel::L3DirectoryMap,
        ],
        CompressionLevel::L3DirectoryMap => [
            CompressionLevel::L3DirectoryMap,
            CompressionLevel::L3DirectoryMap,
            CompressionLevel::L3DirectoryMap,
            CompressionLevel::L3DirectoryMap,
        ],
    };

    for level in levels {
        let text = match level {
            CompressionLevel::L0FullBody => {
                format!("// {}\n{}", candidate.file_path, candidate.body)
            }
            CompressionLevel::L1Signature => {
                format!("{}: {}", candidate.file_path, candidate.signature)
            }
            CompressionLevel::L2FileGroup => {
                format!("{} -> {}", candidate.file_path, candidate.name)
            }
            CompressionLevel::L3DirectoryMap => {
                let dir = Path::new(&candidate.file_path)
                    .parent()
                    .map(|parent| parent.to_string_lossy().to_string())
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| ".".to_string());
                format!("{dir}/ ({})", candidate.name)
            }
        };
        if text.len().div_ceil(4) <= remaining_tokens {
            return (level, text);
        }
    }

    let compact = format!("{} ({})", candidate.file_path, candidate.name);
    (CompressionLevel::L3DirectoryMap, compact)
}

fn split_identifier_parts(lower: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = lower.split('_').filter(|part| !part.is_empty()).collect();
    if parts.len() > 1 {
        parts.push(lower);
    }
    parts
}

fn fnv1a_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}
