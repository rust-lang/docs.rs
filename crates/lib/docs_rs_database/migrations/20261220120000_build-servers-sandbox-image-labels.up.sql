-- OCI labels of the sandbox image, NULL for images built without them
ALTER TABLE build_servers
    ADD COLUMN sandbox_image_revision TEXT,
    ADD COLUMN sandbox_image_repository TEXT;
