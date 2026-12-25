-- Interactive sign-in moved out of the runtime; the verifiers of unfinished
-- flows are the only values the flow table alone referred to.
DELETE FROM credentials_secrets WHERE secret_kind = 'auth.oauth.pkce_verifier';
DROP TABLE credentials_flows;
