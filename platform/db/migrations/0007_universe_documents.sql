ALTER TABLE "templates" ADD COLUMN "universe_id" uuid;--> statement-breakpoint
ALTER TABLE "templates" ADD COLUMN "starter" boolean DEFAULT false NOT NULL;--> statement-breakpoint
ALTER TABLE "templates" ADD CONSTRAINT "templates_universe_id_universes_id_fk" FOREIGN KEY ("universe_id") REFERENCES "public"."universes"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
CREATE UNIQUE INDEX "templates_universe_uidx" ON "templates" USING btree ("universe_id") WHERE "templates"."universe_id" IS NOT NULL;--> statement-breakpoint
ALTER TABLE "templates" ADD CONSTRAINT "templates_starter_document" CHECK (NOT "templates"."starter" OR "templates"."universe_id" IS NOT NULL);