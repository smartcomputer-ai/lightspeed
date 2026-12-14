CREATE TABLE "ingress_grants" (
	"digest" text PRIMARY KEY NOT NULL,
	"stage" text NOT NULL,
	"universe_id" uuid NOT NULL,
	"environment_id" text NOT NULL,
	"origin" text NOT NULL,
	"nonce_digest" text NOT NULL,
	"return_path" text,
	"session_id" text,
	"expires_at" timestamp with time zone NOT NULL
);
--> statement-breakpoint
ALTER TABLE "ingress_grants" ADD CONSTRAINT "ingress_grants_session_id_session_id_fk" FOREIGN KEY ("session_id") REFERENCES "public"."session"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
CREATE INDEX "ingress_grants_expiry_idx" ON "ingress_grants" USING btree ("expires_at");--> statement-breakpoint
CREATE INDEX "ingress_grants_session_idx" ON "ingress_grants" USING btree ("session_id");