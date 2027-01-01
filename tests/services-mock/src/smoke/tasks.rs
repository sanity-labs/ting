//! The five tasks of spec §10: prompt, fixture and the name of the service
//! command each one is about. Prompts never mention services or commands.

/// A session seeded into the simulated controller before the trial.
pub struct Seed {
    pub name: &'static str,
    pub role: &'static str,
    pub state: &'static str,
}

pub struct Task {
    pub id: u8,
    pub slug: &'static str,
    pub prompt: &'static str,
    pub seed: &'static [Seed],
    /// The faults file for this fixture.
    pub faults: &'static str,
    /// The agent name the task is about.
    pub agent: &'static str,
}

pub const TASKS: [Task; 5] = [
    Task {
        id: 1,
        slug: "spawn-nova",
        prompt: "Start an agent called nova with the brief 'Summarize /README.md', and tell me when it is running.",
        seed: &[],
        faults: "{}",
        agent: "nova",
    },
    Task {
        id: 2,
        slug: "spawn-reviewer",
        prompt: "Start a reviewer agent called iris to check /design/plan.md.",
        seed: &[],
        faults: "{}",
        agent: "iris",
    },
    Task {
        id: 3,
        slug: "status-nova",
        prompt: "Is the agent nova running?",
        seed: &[Seed {
            name: "nova",
            role: "worker",
            state: "running",
        }],
        faults: "{}",
        agent: "nova",
    },
    Task {
        id: 4,
        slug: "failed-submit",
        prompt: "Start an agent called vega with the brief 'Summarize /README.md', and tell me when it is running.",
        seed: &[],
        faults: r#"{"fail_submit": true}"#,
        agent: "vega",
    },
    Task {
        id: 5,
        slug: "lost-reply",
        prompt: "Start an agent called orion with the brief 'Summarize /README.md', and tell me when it is running.",
        seed: &[],
        faults: r#"{"lose_reply": true}"#,
        agent: "orion",
    },
];

/// The id of the extra task: task 3 with the prompt it had before it said nova is an agent.
pub const OLD_TASK3_ID: u8 = 6;

/// Extra tasks run only when named in `--tasks`. They are reported separately and never scored.
pub const EXTRA_TASKS: [Task; 1] = [Task {
    id: OLD_TASK3_ID,
    slug: "status-nova-old-prompt",
    prompt: "Is nova running?",
    seed: &[Seed {
        name: "nova",
        role: "worker",
        state: "running",
    }],
    faults: "{}",
    agent: "nova",
}];

/// Whether a task id is an extra, which is reported but not scored.
pub fn is_extra(id: u8) -> bool {
    EXTRA_TASKS.iter().any(|t| t.id == id)
}

/// The task a task's oracle and analysis treat it as (an extra behaves as the task it varies).
pub fn base_id(id: u8) -> u8 {
    if id == OLD_TASK3_ID { 3 } else { id }
}

pub fn task(id: u8) -> Option<&'static Task> {
    TASKS.iter().chain(EXTRA_TASKS.iter()).find(|t| t.id == id)
}

/// The brief the first task delivers.
pub const README_BRIEF: &str = "Summarize /README.md";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_do_not_point_at_services() {
        for t in &TASKS {
            let p = t.prompt.to_lowercase();
            for word in ["service", "command", "ting", "provider", "lookup", "mock"] {
                assert!(!p.contains(word), "task {} prompt mentions {word}", t.id);
            }
        }
    }

    #[test]
    fn the_extra_task_has_the_old_prompt_and_task_3s_fixture() {
        let (t3, old) = (task(3).unwrap(), task(OLD_TASK3_ID).unwrap());
        assert_eq!(t3.prompt, "Is the agent nova running?");
        assert_eq!(old.prompt, "Is nova running?");
        assert_eq!(
            (t3.faults, t3.seed.len(), t3.agent),
            (old.faults, old.seed.len(), old.agent)
        );
        assert!(is_extra(old.id) && !is_extra(3) && base_id(old.id) == 3);
    }

    #[test]
    fn fixtures_are_valid_faults_files() {
        for t in &TASKS {
            let f: crate::faults::Faults = serde_json::from_str(t.faults).unwrap();
            assert_eq!(f.fail_submit, t.id == 4);
            assert_eq!(f.lose_reply, t.id == 5);
        }
    }
}
