CREATE TABLE "application_endpoints" (
	"id" uuid PRIMARY KEY DEFAULT gen_random_uuid() NOT NULL,
	"application_id" uuid NOT NULL,
	"origin" text NOT NULL,
	"access" text NOT NULL,
	"universe_id" uuid,
	"environment_id" text,
	"service_id" text,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "application_endpoints_application_id_unique" UNIQUE("application_id"),
	CONSTRAINT "application_endpoints_origin_unique" UNIQUE("origin"),
	CONSTRAINT "application_endpoints_access" CHECK ("application_endpoints"."access" IN ('private', 'public')),
	CONSTRAINT "application_endpoints_one_target" CHECK (
    ("application_endpoints"."environment_id" IS NOT NULL AND "application_endpoints"."universe_id" IS NOT NULL AND "application_endpoints"."service_id" IS NULL)
    OR ("application_endpoints"."environment_id" IS NULL AND "application_endpoints"."service_id" IS NOT NULL)
  )
);
--> statement-breakpoint
CREATE TABLE "applications" (
	"id" uuid PRIMARY KEY DEFAULT gen_random_uuid() NOT NULL,
	"organization_id" text NOT NULL,
	"universe_id" uuid,
	"name" text NOT NULL,
	"enabled" boolean DEFAULT true NOT NULL,
	"created_by" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
-- Pending grants predate application identity. Require a fresh authorization.
DELETE FROM "ingress_grants";--> statement-breakpoint
ALTER TABLE "ingress_grants" ALTER COLUMN "universe_id" DROP NOT NULL;--> statement-breakpoint
ALTER TABLE "ingress_grants" ALTER COLUMN "environment_id" DROP NOT NULL;--> statement-breakpoint
ALTER TABLE "ingress_grants" ADD COLUMN "application_id" uuid NOT NULL;--> statement-breakpoint
ALTER TABLE "ingress_grants" ADD COLUMN "organization_id" text NOT NULL;--> statement-breakpoint
ALTER TABLE "oauth_apps" ADD COLUMN "application_id" uuid DEFAULT gen_random_uuid() NOT NULL;--> statement-breakpoint
ALTER TABLE "oauth_apps" ALTER COLUMN "application_id" DROP DEFAULT;--> statement-breakpoint
INSERT INTO "applications" (id, organization_id, name, enabled, created_by, created_at, updated_at)
SELECT a.application_id, a.organization_id, coalesce(c.name, a.client_id), NOT coalesce(c.disabled, false),
       a.created_by, a.created_at, a.updated_at
FROM oauth_apps a JOIN oauth_client c USING (client_id);--> statement-breakpoint
ALTER TABLE "application_endpoints" ADD CONSTRAINT "application_endpoints_application_id_applications_id_fk" FOREIGN KEY ("application_id") REFERENCES "public"."applications"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "applications" ADD CONSTRAINT "applications_organization_id_organization_id_fk" FOREIGN KEY ("organization_id") REFERENCES "public"."organization"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "applications" ADD CONSTRAINT "applications_universe_id_universes_lightspeed_universe_id_fk" FOREIGN KEY ("universe_id") REFERENCES "public"."universes"("lightspeed_universe_id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
CREATE UNIQUE INDEX "application_endpoints_environment_idx" ON "application_endpoints" USING btree ("universe_id","environment_id");--> statement-breakpoint
CREATE INDEX "applications_organization_idx" ON "applications" USING btree ("organization_id");--> statement-breakpoint
CREATE INDEX "applications_universe_idx" ON "applications" USING btree ("universe_id");--> statement-breakpoint
ALTER TABLE "oauth_apps" ADD CONSTRAINT "oauth_apps_application_id_applications_id_fk" FOREIGN KEY ("application_id") REFERENCES "public"."applications"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "oauth_apps" ADD CONSTRAINT "oauth_apps_application_id_unique" UNIQUE("application_id");