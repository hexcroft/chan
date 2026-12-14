-- Allow per-devserver durable revocation jobs for tunnel-scoped PAT cuts.
-- The job targets one (owner_user_id, devserver_id) pair, keyed by owner and
-- devserver, with subject_user_id pinned to owner_user_id for cascading
-- cleanup and exhaustion audit attribution.
ALTER TABLE control_revocation_jobs
    DROP CONSTRAINT control_revocation_jobs_kind_check,
    DROP CONSTRAINT control_revocation_jobs_check,
    ADD CONSTRAINT control_revocation_jobs_kind_check
        CHECK (kind IN ('exact', 'devserver', 'subject', 'account_delete')),
    ADD CONSTRAINT control_revocation_jobs_target_check
        CHECK (
            (kind = 'exact' AND owner_user_id IS NOT NULL AND devserver_id IS NOT NULL)
            OR
            (kind = 'devserver' AND owner_user_id IS NOT NULL AND devserver_id IS NOT NULL AND subject_user_id = owner_user_id)
            OR
            (kind IN ('subject', 'account_delete') AND owner_user_id IS NULL AND devserver_id IS NULL)
        );
