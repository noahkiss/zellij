    /// fork addition: whether `session restart` relaunches the agents it restores, the watchdog's
    /// upgrade restart included. Unset is on; `--resume-agents` and `--no-resume-agents` override
    /// it for one run.
    #[serde(default)]
    pub restart_resume_agents: Option<bool>,
/// [`SessionServiceOptions::restart_resume_agents`] for a caller that may have no
/// `session_service` block at all: `None` when the config does not say.
pub fn configured_restart_resume_agents(extras: Option<&SessionServiceOptions>) -> Option<bool> {
    extras.and_then(|extras| extras.restart_resume_agents)
}

            && self.restart_resume_agents.is_none()
