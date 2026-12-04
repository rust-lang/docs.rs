CREATE INDEX crates_sitemap_bucket_idx ON crates USING btree (left(normalize_crate_name(name), 2));
