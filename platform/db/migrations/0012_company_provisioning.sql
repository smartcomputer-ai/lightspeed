ALTER TABLE "user" ADD COLUMN "external_id" text;--> statement-breakpoint
ALTER TABLE "user" ADD COLUMN "provisioned_at" timestamp with time zone;--> statement-breakpoint
ALTER TABLE "user" ADD COLUMN "provisioning_revision" integer DEFAULT 0 NOT NULL;--> statement-breakpoint
ALTER TABLE "user" ADD COLUMN "expected_issuer" text;--> statement-breakpoint
CREATE UNIQUE INDEX "account_company_identity_idx" ON "account" USING btree ("provider_id","account_id") WHERE "account"."provider_id" LIKE 'company-%';--> statement-breakpoint
ALTER TABLE "user" ADD CONSTRAINT "user_external_id_unique" UNIQUE("external_id");--> statement-breakpoint
ALTER TABLE "user" ADD CONSTRAINT "user_oidc_identity_complete" CHECK (("user"."oidc_issuer" IS NULL) = ("user"."oidc_subject" IS NULL));