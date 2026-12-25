CREATE INDEX environments_open_application_route_idx ON environments (public_endpoint)
    WHERE source_kind = 'provisioned' AND state = 'open' AND public_endpoint IS NOT NULL;
