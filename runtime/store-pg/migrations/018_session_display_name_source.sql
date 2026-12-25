ALTER TABLE sessions ADD COLUMN display_name_source text
    CHECK (display_name_source IS NULL OR
           (display_name IS NOT NULL AND display_name_source IN ('user', 'agent', 'system')));
