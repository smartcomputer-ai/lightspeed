ALTER TABLE "templates" DROP CONSTRAINT "templates_handle_unique";--> statement-breakpoint
ALTER TABLE "template_rules" ADD COLUMN "starter" boolean DEFAULT false NOT NULL;--> statement-breakpoint
ALTER TABLE "templates" ADD COLUMN "deleted_at" timestamp with time zone;--> statement-breakpoint
CREATE UNIQUE INDEX "templates_handle_uidx" ON "templates" USING btree ("handle") WHERE "templates"."deleted_at" IS NULL;--> statement-breakpoint
ALTER TABLE "template_rules" ADD CONSTRAINT "template_rules_starter_no_take_over" CHECK (NOT ("template_rules"."starter" AND "template_rules"."take_over"));