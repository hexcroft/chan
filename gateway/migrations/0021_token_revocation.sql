-- Identity can deny a returned token while profile is unavailable. Keep
-- the handoff on the token until profile reserves its cut atomically.
ALTER TABLE api_tokens
    ADD COLUMN give_back_pending boolean NOT NULL DEFAULT false,
    ADD CONSTRAINT api_tokens_give_back_pending_check
        CHECK (NOT give_back_pending OR (revoked_at IS NOT NULL AND last_used_at IS NOT NULL));

CREATE INDEX api_tokens_give_back_pending_idx
    ON api_tokens (user_id, id) WHERE give_back_pending;

-- A token job follows the subject across owners. A mixed token also
-- targets the devserver it publishes under that subject's account.
ALTER TABLE control_revocation_jobs
    ADD COLUMN token_id uuid,
    DROP CONSTRAINT control_revocation_jobs_kind_check,
    DROP CONSTRAINT control_revocation_jobs_target_check,
    ADD CONSTRAINT control_revocation_jobs_kind_check
        CHECK (kind IN ('exact', 'devserver', 'subject', 'account_delete', 'token')),
    ADD CONSTRAINT control_revocation_jobs_target_check
        CHECK (
            (kind = 'token' AND owner_user_id IS NULL AND token_id IS NOT NULL
             AND token_id <> '00000000-0000-0000-0000-000000000000'::uuid
             AND (devserver_id IS NULL OR devserver_id ~ '^[0-9a-f]{64}$'))
            OR
            (token_id IS NULL AND (
                (kind = 'exact' AND owner_user_id IS NOT NULL AND devserver_id IS NOT NULL)
                OR
                (kind = 'devserver' AND owner_user_id IS NOT NULL AND devserver_id IS NOT NULL AND subject_user_id = owner_user_id)
                OR
                (kind IN ('subject', 'account_delete') AND owner_user_id IS NULL AND devserver_id IS NULL)
            ))
        );
