CREATE TABLE "template_rules" (
	"id" uuid PRIMARY KEY DEFAULT gen_random_uuid() NOT NULL,
	"template_id" uuid NOT NULL,
	"scope" text NOT NULL,
	"organization_id" text,
	"mode" text NOT NULL,
	"take_over" boolean DEFAULT false NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "template_rules_organization_scope" CHECK (("template_rules"."organization_id" IS NOT NULL) = ("template_rules"."scope" = 'organization')),
	CONSTRAINT "template_rules_take_over_required" CHECK (NOT "template_rules"."take_over" OR "template_rules"."mode" = 'required')
);
--> statement-breakpoint
CREATE TABLE "templates" (
	"id" uuid PRIMARY KEY DEFAULT gen_random_uuid() NOT NULL,
	"handle" text NOT NULL,
	"display_name" text,
	"description" text,
	"tags" jsonb DEFAULT '[]'::jsonb NOT NULL,
	"metadata" jsonb DEFAULT '{}'::jsonb NOT NULL,
	"content" jsonb DEFAULT '{}'::jsonb NOT NULL,
	"content_hash" text NOT NULL,
	"updated_by" text,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "templates_handle_unique" UNIQUE("handle")
);
--> statement-breakpoint
CREATE TABLE "universe_template_choices" (
	"universe_id" uuid NOT NULL,
	"template_id" uuid NOT NULL,
	"take_over" boolean DEFAULT false NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "universe_template_choices_universe_id_template_id_pk" PRIMARY KEY("universe_id","template_id")
);
--> statement-breakpoint
CREATE TABLE "universe_template_resources" (
	"universe_id" uuid NOT NULL,
	"kind" text NOT NULL,
	"resource_id" text NOT NULL,
	"path" text DEFAULT '' NOT NULL,
	"template_id" uuid NOT NULL,
	"entry_hash" text,
	"revision" integer,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "universe_template_resources_universe_id_kind_resource_id_path_pk" PRIMARY KEY("universe_id","kind","resource_id","path")
);
--> statement-breakpoint
CREATE TABLE "universe_templates" (
	"universe_id" uuid NOT NULL,
	"template_id" uuid NOT NULL,
	"applied_hash" text,
	"status" text DEFAULT 'pending' NOT NULL,
	"apply_request" uuid DEFAULT gen_random_uuid() NOT NULL,
	"report" jsonb,
	"attempts" integer DEFAULT 0 NOT NULL,
	"next_attempt_at" timestamp with time zone,
	"applied_at" timestamp with time zone,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "universe_templates_universe_id_template_id_pk" PRIMARY KEY("universe_id","template_id")
);
--> statement-breakpoint
ALTER TABLE "template_rules" ADD CONSTRAINT "template_rules_template_id_templates_id_fk" FOREIGN KEY ("template_id") REFERENCES "public"."templates"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "template_rules" ADD CONSTRAINT "template_rules_organization_id_organization_id_fk" FOREIGN KEY ("organization_id") REFERENCES "public"."organization"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "universe_template_choices" ADD CONSTRAINT "universe_template_choices_universe_id_universes_id_fk" FOREIGN KEY ("universe_id") REFERENCES "public"."universes"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "universe_template_choices" ADD CONSTRAINT "universe_template_choices_template_id_templates_id_fk" FOREIGN KEY ("template_id") REFERENCES "public"."templates"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "universe_template_resources" ADD CONSTRAINT "universe_template_resources_universe_id_universes_id_fk" FOREIGN KEY ("universe_id") REFERENCES "public"."universes"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "universe_template_resources" ADD CONSTRAINT "universe_template_resources_template_id_templates_id_fk" FOREIGN KEY ("template_id") REFERENCES "public"."templates"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "universe_templates" ADD CONSTRAINT "universe_templates_universe_id_universes_id_fk" FOREIGN KEY ("universe_id") REFERENCES "public"."universes"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "universe_templates" ADD CONSTRAINT "universe_templates_template_id_templates_id_fk" FOREIGN KEY ("template_id") REFERENCES "public"."templates"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
CREATE UNIQUE INDEX "template_rules_template_scope_uidx" ON "template_rules" USING btree ("template_id","scope",coalesce("organization_id", ''));--> statement-breakpoint
CREATE INDEX "template_rules_organization_idx" ON "template_rules" USING btree ("organization_id");--> statement-breakpoint
CREATE INDEX "universe_template_choices_template_idx" ON "universe_template_choices" USING btree ("template_id");--> statement-breakpoint
CREATE INDEX "universe_template_resources_link_idx" ON "universe_template_resources" USING btree ("universe_id","template_id");--> statement-breakpoint
CREATE INDEX "universe_templates_template_idx" ON "universe_templates" USING btree ("template_id");--> statement-breakpoint
CREATE INDEX "universe_templates_due_idx" ON "universe_templates" USING btree ("status","next_attempt_at");