-- the most memory the server gives to a build, NULL when not limited
ALTER TABLE build_servers
    ADD COLUMN max_build_memory_bytes BIGINT;
