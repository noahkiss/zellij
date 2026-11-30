    /// The session the server was started for (`--session`). Without it, an unqualified call is
    /// about the pane's own session, read at each call so a `rename-session` is followed.
    session: Option<String>,
    /// The session an unqualified call is about: the one the server was started for, else the
    /// pane's own session by its current name.
    fn ambient_session(&self) -> Option<String> {
        self.session.clone().or_else(invoke::ambient_session)
    }

            session,
        let ambient = self.ambient_session();
        let plan = match invoke::plan(name, &arguments, ambient.as_deref(), &target).await {
            Ok(plan) => plan,
            // a call that could not be turned into a command line never ran, and the caller is
            // told what was missing rather than being handed an empty result
            Err(message) => {
                return with_host(
                    failed(message, json!({"reason": reason::BAD_ARGUMENTS})),
                    &target,
                )
            },
        };
            match invoke::then_wait(&arguments, ambient.as_deref(), &target) {
        let ambient = self.ambient_session();
                let caller = invoke::ambient_session().or_else(|| self.session.clone());
                    self.ambient_session()
        let ambient = self.ambient_session();
                    ambient.as_deref()
