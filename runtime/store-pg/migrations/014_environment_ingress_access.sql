ALTER TABLE environments ADD COLUMN ingress_access text;

-- Before access modes, every provisioned endpoint was public.
UPDATE environments SET ingress_access = 'public' WHERE public_endpoint IS NOT NULL;

ALTER TABLE environments ADD CONSTRAINT environments_ingress_access_check CHECK (
    (public_endpoint IS NULL) = (ingress_access IS NULL)
    AND ingress_access IN ('universe', 'public')
);
