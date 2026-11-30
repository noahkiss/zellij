/// The session an unqualified tool call is about: whatever this server was started inside, by its
/// current name, so a `rename-session` is followed.
    zellij_utils::sessions::own_session_name().filter(|name| !name.is_empty())
