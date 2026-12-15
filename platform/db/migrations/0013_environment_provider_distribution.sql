CREATE TABLE "environment_provider_rules" (
	"id" uuid PRIMARY KEY DEFAULT gen_random_uuid() NOT NULL,
	"provider_id" text NOT NULL,
	"scope" text NOT NULL,
	"organization_id" text,
	"mode" text NOT NULL,
	CONSTRAINT "environment_provider_rules_organization_scope" CHECK (("environment_provider_rules"."organization_id" IS NOT NULL) = ("environment_provider_rules"."scope" = 'organization'))
);
--> statement-breakpoint
CREATE TABLE "universe_provider_choices" (
	"universe_id" uuid NOT NULL,
	"provider_id" text NOT NULL,
	CONSTRAINT "universe_provider_choices_universe_id_provider_id_pk" PRIMARY KEY("universe_id","provider_id")
);
--> statement-breakpoint
CREATE TABLE "universe_provider_sync" (
	"universe_id" uuid PRIMARY KEY NOT NULL,
	"status" text NOT NULL,
	"error" text,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
ALTER TABLE "environment_provider_rules" ADD CONSTRAINT "environment_provider_rules_organization_id_organization_id_fk" FOREIGN KEY ("organization_id") REFERENCES "public"."organization"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "universe_provider_choices" ADD CONSTRAINT "universe_provider_choices_universe_id_universes_id_fk" FOREIGN KEY ("universe_id") REFERENCES "public"."universes"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "universe_provider_sync" ADD CONSTRAINT "universe_provider_sync_universe_id_universes_id_fk" FOREIGN KEY ("universe_id") REFERENCES "public"."universes"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
CREATE UNIQUE INDEX "environment_provider_rules_scope_uidx" ON "environment_provider_rules" USING btree ("provider_id","scope",coalesce("organization_id", ''));--> statement-breakpoint
CREATE INDEX "universe_provider_choices_provider_idx" ON "universe_provider_choices" USING btree ("provider_id");