ALTER TABLE environment_providers DROP COLUMN available_to_all_universes;
COMMENT ON TABLE environment_provider_bindings IS
    'Explicit grants allowing a universe to use one deployment provider.';
