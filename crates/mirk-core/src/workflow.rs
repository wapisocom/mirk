use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use thiserror::Error;

use crate::router::{classify_task, RoutingDecision, RoutingMode, SmartRouter};
use crate::skills::{SkillEngine, SkillSelectionReport};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowNodeKind {
    Plan,
    SkillDiscovery,
    CodeExecute,
    DesignAudit,
    VerifyTests,
    ApprovalGate,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowNode {
    pub id: String,
    pub title: String,
    pub kind: WorkflowNodeKind,
    pub prompt_or_cmd: String,
    pub mode: RoutingMode,
    pub step_token_budget: usize,
    pub depends_on: Vec<String>,
}

/// Reusable Mirk Workflow DAG (compatible with Devsly AI Stacks `u/<slug>`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowBlueprint {
    pub slug: String,
    pub title: String,
    pub description: String,
    pub devsly_stack_ref: Option<String>,
    pub nodes: Vec<WorkflowNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedWorkflowNode {
    pub order_index: usize,
    pub node: WorkflowNode,
    pub routing: RoutingDecision,
    pub skills: SkillSelectionReport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledWorkflowPlan {
    pub slug: String,
    pub topological_steps: Vec<PlannedWorkflowNode>,
    pub total_estimated_cost_usd: f64,
    pub total_saved_skill_tokens: usize,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum WorkflowError {
    #[error("Workflow contains duplicate node id `{0}`")]
    DuplicateNodeId(String),
    #[error("Node `{node_id}` depends on unknown node `{missing_dep}`")]
    MissingDependency {
        node_id: String,
        missing_dep: String,
    },
    #[error("Workflow graph contains a dependency cycle")]
    CycleDetected,
    #[error("No feasible model available for workflow node `{0}`")]
    NoFeasibleEngine(String),
}

impl WorkflowBlueprint {
    /// Validates acyclicity via Kahn's topological sort and assigns each DAG node
    /// its own optimal model + Top-$k$ Devsly MCP skills so cheap steps never burn frontier tokens!
    pub fn compile_plan(
        &self,
        session_id: &str,
        router: &SmartRouter,
        skill_engine: &SkillEngine,
        session_budget_usd: f64,
    ) -> Result<CompiledWorkflowPlan, WorkflowError> {
        let mut by_id: HashMap<&str, &WorkflowNode> = HashMap::new();
        for n in &self.nodes {
            if by_id.insert(n.id.as_str(), n).is_some() {
                return Err(WorkflowError::DuplicateNodeId(n.id.clone()));
            }
        }

        let mut indegree: HashMap<&str, usize> = HashMap::new();
        let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();

        for n in &self.nodes {
            indegree.insert(n.id.as_str(), n.depends_on.len());
            for dep in &n.depends_on {
                if !by_id.contains_key(dep.as_str()) {
                    return Err(WorkflowError::MissingDependency {
                        node_id: n.id.clone(),
                        missing_dep: dep.clone(),
                    });
                }
                dependents
                    .entry(dep.as_str())
                    .or_default()
                    .push(n.id.as_str());
            }
        }

        let mut queue: VecDeque<&str> = self
            .nodes
            .iter()
            .filter(|n| indegree.get(n.id.as_str()).copied().unwrap_or(0) == 0)
            .map(|n| n.id.as_str())
            .collect();

        let mut ordered_ids = Vec::with_capacity(self.nodes.len());
        while let Some(id) = queue.pop_front() {
            ordered_ids.push(id);
            if let Some(children) = dependents.get(id) {
                for &child in children {
                    if let Some(deg) = indegree.get_mut(child) {
                        *deg -= 1;
                        if *deg == 0 {
                            queue.push_back(child);
                        }
                    }
                }
            }
        }

        if ordered_ids.len() != self.nodes.len() {
            return Err(WorkflowError::CycleDetected);
        }

        let mut topological_steps = Vec::with_capacity(ordered_ids.len());
        let mut total_estimated_cost_usd = 0.0;
        let mut total_saved_skill_tokens = 0usize;

        for (idx, id) in ordered_ids.into_iter().enumerate() {
            let node = by_id[id].clone();
            let profile = classify_task(&node.prompt_or_cmd, node.step_token_budget);
            let remaining = (session_budget_usd - total_estimated_cost_usd).max(0.02);

            let routing = router
                .route(session_id, &profile, node.mode, remaining, &HashSet::new())
                .ok_or_else(|| WorkflowError::NoFeasibleEngine(node.id.clone()))?;

            let chosen_cost = routing
                .rankings
                .iter()
                .find(|r| r.engine == routing.selected_engine)
                .map(|r| r.estimated_cost_usd)
                .unwrap_or(0.0);
            total_estimated_cost_usd += chosen_cost;

            let skills = skill_engine.recommend(&node.prompt_or_cmd, profile.category);
            total_saved_skill_tokens += skills.saved_schema_tokens;

            topological_steps.push(PlannedWorkflowNode {
                order_index: idx + 1,
                node,
                routing,
                skills,
            });
        }

        Ok(CompiledWorkflowPlan {
            slug: self.slug.clone(),
            topological_steps,
            total_estimated_cost_usd,
            total_saved_skill_tokens,
        })
    }

    /// Standard built-in Fullstack Ship Workflow integrating Devsly Design Audit + Approval Gate.
    pub fn default_fullstack_ship_workflow() -> Self {
        Self {
            slug: "fullstack-verified-ship".to_string(),
            title: "Verified Feature & UI Ship Pipeline".to_string(),
            description: "Decomposes discovery, critical code edit, Devsly design audit, local test verification, and git push approval across specialized models.".to_string(),
            devsly_stack_ref: Some("u/wapisocom/mirk-pro-stack".to_string()),
            nodes: vec![
                WorkflowNode {
                    id: "discover".to_string(),
                    title: "Index & Boilerplate Scan".to_string(),
                    kind: WorkflowNodeKind::Plan,
                    prompt_or_cmd: "Read boilerplate structure and summarize symbols".to_string(),
                    mode: RoutingMode::EconomyUltraToken,
                    step_token_budget: 900,
                    depends_on: vec![],
                },
                WorkflowNode {
                    id: "implement".to_string(),
                    title: "Core Feature Implementation".to_string(),
                    kind: WorkflowNodeKind::CodeExecute,
                    prompt_or_cmd: "Edit src/lib.rs and implement session handler".to_string(),
                    mode: RoutingMode::CriticalCode,
                    step_token_budget: 2400,
                    depends_on: vec!["discover".to_string()],
                },
                WorkflowNode {
                    id: "design_audit".to_string(),
                    title: "Devsly Page Design & Contrast Audit".to_string(),
                    kind: WorkflowNodeKind::DesignAudit,
                    prompt_or_cmd: "Audit landing page UI design contrast and WCAG alignment".to_string(),
                    mode: RoutingMode::Balanced,
                    step_token_budget: 1200,
                    depends_on: vec!["implement".to_string()],
                },
                WorkflowNode {
                    id: "verify_and_push".to_string(),
                    title: "Test Gate & Git Push Approval".to_string(),
                    kind: WorkflowNodeKind::ApprovalGate,
                    prompt_or_cmd: "Run cargo test in terminal and git push origin main".to_string(),
                    mode: RoutingMode::CriticalCode,
                    step_token_budget: 1000,
                    depends_on: vec!["design_audit".to_string()],
                },
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_dag_topologically_and_rejects_cycles() {
        let router = SmartRouter::new();
        let skills = SkillEngine::with_devsly_catalog();
        let wf = WorkflowBlueprint::default_fullstack_ship_workflow();

        let compiled = wf
            .compile_plan("sess-wf", &router, &skills, 3.0)
            .expect("valid DAG should compile");
        assert_eq!(compiled.topological_steps.len(), 4);
        assert_eq!(compiled.topological_steps[0].node.id, "discover");
        assert_eq!(compiled.topological_steps[3].node.id, "verify_and_push");
        assert!(compiled.total_saved_skill_tokens > 8_000);

        // Introduce cycle: discover -> verify_and_push
        let mut cyclic = wf;
        cyclic.nodes[0]
            .depends_on
            .push("verify_and_push".to_string());
        assert_eq!(
            cyclic
                .compile_plan("sess-wf", &router, &skills, 3.0)
                .unwrap_err(),
            WorkflowError::CycleDetected
        );
    }
}
