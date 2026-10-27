-- 0008: bytewise prefix index on deployments.route, for the store-side listing of the
-- definitions anchored at an object (the object DELETE cascade and the ancestor-creation check).
-- Without it the route primary key cannot serve a left-anchored range under a non-C collation,
-- and each listing scans the whole table. An operator may pre-create it out-of-band with
-- CREATE INDEX CONCURRENTLY IF NOT EXISTS (this migration is then a no-op).
CREATE INDEX IF NOT EXISTS deployments_route_pattern
    ON deployments (route text_pattern_ops);

-- The lifecycle hooks only: the parent of a process-isolation worker reads their registrants
-- from the store on every invocation, so the read must not scan every deployment.
CREATE INDEX IF NOT EXISTS deployments_hook_routes
    ON deployments (route) WHERE route ~ ':(onCreate|onChange|onDelete)$';
