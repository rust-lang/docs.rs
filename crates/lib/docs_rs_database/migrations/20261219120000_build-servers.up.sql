CREATE TABLE build_servers (
    name TEXT PRIMARY KEY,
    rustc_version TEXT NOT NULL,
    -- resolved sandbox image incl. digest; NULL for local images without one
    sandbox_image TEXT,
    last_ping TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- replaced by build_servers.rustc_version
DELETE FROM config WHERE name = 'rustc_version';
