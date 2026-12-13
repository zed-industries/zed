use crate::error::RouterError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Anthropic,
    OpenAi,
    Gemini,
    Local,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadRole {
    InlineTabPrediction,
    FastApply,
    DeepPlanning,
    AirGappedLocal,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelRoute {
    pub role: WorkloadRole,
    pub provider: ProviderKind,
    pub model_id: String,
    pub allow_weak_retry: bool,
}

pub fn route_for_role(role: WorkloadRole, air_gapped: bool) -> ModelRoute {
    if air_gapped {
        let model_id = match role {
            WorkloadRole::InlineTabPrediction => "zeta-2.1-local",
            WorkloadRole::FastApply => "aixapply-rl-local",
            WorkloadRole::DeepPlanning | WorkloadRole::AirGappedLocal => "qwen3-32b-local",
        };
        return ModelRoute {
            role,
            provider: ProviderKind::Local,
            model_id: model_id.to_string(),
            // Never route complex refactors into cheap retry loops.
            allow_weak_retry: false,
        };
    }

    match role {
        WorkloadRole::InlineTabPrediction => ModelRoute {
            role,
            provider: ProviderKind::Local,
            model_id: "zeta-2.1".to_string(),
            allow_weak_retry: false,
        },
        WorkloadRole::FastApply => ModelRoute {
            role,
            provider: ProviderKind::OpenAi,
            model_id: "fast-apply-specialized".to_string(),
            allow_weak_retry: false,
        },
        WorkloadRole::DeepPlanning => ModelRoute {
            role,
            provider: ProviderKind::Anthropic,
            model_id: "claude-opus".to_string(),
            allow_weak_retry: false,
        },
        WorkloadRole::AirGappedLocal => ModelRoute {
            role,
            provider: ProviderKind::Local,
            model_id: "qwen3-32b-local".to_string(),
            allow_weak_retry: false,
        },
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnUsage {
    pub stage: String,
    pub input_tokens: u64,
    pub cached_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub thinking_tokens: u64,
}

pub fn estimate_turn_cost_usd(provider: ProviderKind, usage: &TurnUsage) -> f64 {
    let (input_per_m, cached_read_per_m, cache_write_per_m, output_per_m) = match provider {
        ProviderKind::Anthropic => (3.00, 0.30, 3.75, 15.00),
        ProviderKind::OpenAi => (2.50, 0.25, 2.50, 10.00),
        ProviderKind::Gemini => (1.25, 0.125, 1.25, 5.00),
        ProviderKind::Local => return 0.0,
    };

    let uncached_input = usage.input_tokens.saturating_sub(usage.cached_read_tokens);
    let total_output_and_thinking = usage.output_tokens + usage.thinking_tokens;

    (uncached_input as f64 * input_per_m
        + usage.cached_read_tokens as f64 * cached_read_per_m
        + usage.cache_write_tokens as f64 * cache_write_per_m
        + total_output_and_thinking as f64 * output_per_m)
        / 1_000_000.0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillCarryItem {
    pub name: String,
    pub bytes: usize,
    pub estimated_tokens: usize,
    pub exceeds_budget: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillCarryReport {
    pub total_tokens: usize,
    pub warn_threshold_tokens: usize,
    pub skills: Vec<SkillCarryItem>,
    pub oversized_skills: Vec<String>,
}

pub fn audit_skill_carry(
    skills: &[(&str, &str)],
    warn_threshold_tokens: usize,
) -> Result<SkillCarryReport, RouterError> {
    if warn_threshold_tokens == 0 {
        return Err(RouterError::InvalidSkillAudit(
            "warn_threshold_tokens must be greater than zero".to_string(),
        ));
    }
    let mut items = Vec::with_capacity(skills.len());
    let mut oversized_skills = Vec::new();
    let mut total_tokens = 0usize;

    for (name, body) in skills {
        let estimated_tokens = body.len().div_ceil(4);
        total_tokens += estimated_tokens;
        let exceeds_budget = estimated_tokens > warn_threshold_tokens;
        if exceeds_budget {
            oversized_skills.push((*name).to_string());
        }
        items.push(SkillCarryItem {
            name: (*name).to_string(),
            bytes: body.len(),
            estimated_tokens,
            exceeds_budget,
        });
    }

    Ok(SkillCarryReport {
        total_tokens,
        warn_threshold_tokens,
        skills: items,
        oversized_skills,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardBudgetBreaker {
    pub per_task_limit_usd: f64,
    pub daily_limit_usd: f64,
    pub task_spent_usd: f64,
    pub daily_spent_usd: f64,
    pub total_thinking_tokens: u64,
    pub turns_recorded: usize,
}

impl HardBudgetBreaker {
    pub fn new(per_task_limit_usd: f64, daily_limit_usd: f64) -> Result<Self, RouterError> {
        if per_task_limit_usd <= 0.0 || daily_limit_usd <= 0.0 {
            return Err(RouterError::InvalidBudget(
                "budget limits must be positive".to_string(),
            ));
        }
        Ok(Self {
            per_task_limit_usd,
            daily_limit_usd,
            task_spent_usd: 0.0,
            daily_spent_usd: 0.0,
            total_thinking_tokens: 0,
            turns_recorded: 0,
        })
    }

    /// Deterministic pre-dispatch gate executed before every LLM call (`forge budget --hard`).
    pub fn check_before_dispatch(&self, estimated_next_usd: f64) -> Result<(), RouterError> {
        if self.task_spent_usd + estimated_next_usd > self.per_task_limit_usd {
            return Err(RouterError::BudgetExceeded {
                scope: "per_task".to_string(),
                spent_usd: self.task_spent_usd + estimated_next_usd,
                limit_usd: self.per_task_limit_usd,
            });
        }
        if self.daily_spent_usd + estimated_next_usd > self.daily_limit_usd {
            return Err(RouterError::BudgetExceeded {
                scope: "daily".to_string(),
                spent_usd: self.daily_spent_usd + estimated_next_usd,
                limit_usd: self.daily_limit_usd,
            });
        }
        Ok(())
    }

    pub fn record_usage(&mut self, provider: ProviderKind, usage: &TurnUsage) -> f64 {
        let cost = estimate_turn_cost_usd(provider, usage);
        self.task_spent_usd += cost;
        self.daily_spent_usd += cost;
        self.total_thinking_tokens += usage.thinking_tokens;
        self.turns_recorded += 1;
        cost
    }
}
