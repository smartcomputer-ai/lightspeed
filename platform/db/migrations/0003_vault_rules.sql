CREATE TABLE "universe_vault_choices" (
	"universe_id" uuid NOT NULL,
	"vault_id" uuid NOT NULL,
	"position" integer NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "universe_vault_choices_universe_id_vault_id_pk" PRIMARY KEY("universe_id","vault_id")
);
--> statement-breakpoint
CREATE TABLE "vault_rules" (
	"id" uuid PRIMARY KEY DEFAULT gen_random_uuid() NOT NULL,
	"vault_id" uuid NOT NULL,
	"scope" text NOT NULL,
	"organization_id" text,
	"mode" text NOT NULL,
	"position" integer DEFAULT 0 NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "vault_rules_organization_scope" CHECK (("vault_rules"."organization_id" IS NOT NULL) = ("vault_rules"."scope" = 'organization'))
);
--> statement-breakpoint
ALTER TABLE "universe_vault_choices" ADD CONSTRAINT "universe_vault_choices_universe_id_universes_id_fk" FOREIGN KEY ("universe_id") REFERENCES "public"."universes"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "vault_rules" ADD CONSTRAINT "vault_rules_organization_id_organization_id_fk" FOREIGN KEY ("organization_id") REFERENCES "public"."organization"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
CREATE INDEX "universe_vault_choices_vault_idx" ON "universe_vault_choices" USING btree ("vault_id");--> statement-breakpoint
CREATE UNIQUE INDEX "vault_rules_vault_scope_uidx" ON "vault_rules" USING btree ("vault_id","scope",coalesce("organization_id", ''));--> statement-breakpoint
CREATE INDEX "vault_rules_organization_idx" ON "vault_rules" USING btree ("organization_id");