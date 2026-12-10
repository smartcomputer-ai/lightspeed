CREATE TABLE "mcp_oauth_sign_ins" (
	"id" uuid PRIMARY KEY DEFAULT gen_random_uuid() NOT NULL,
	"universe_id" uuid NOT NULL,
	"user_id" text NOT NULL,
	"server_id" text NOT NULL,
	"server_revision" integer NOT NULL,
	"state_hash" text NOT NULL,
	"code_verifier" text,
	"redirect_uri" text NOT NULL,
	"resource" text NOT NULL,
	"scopes" jsonb DEFAULT '[]'::jsonb NOT NULL,
	"authorization" jsonb NOT NULL,
	"status" text DEFAULT 'pending' NOT NULL,
	"credential_id" text,
	"error" text,
	"expires_at" timestamp with time zone NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "mcp_oauth_sign_ins_state_hash_unique" UNIQUE("state_hash")
);
--> statement-breakpoint
ALTER TABLE "mcp_oauth_sign_ins" ADD CONSTRAINT "mcp_oauth_sign_ins_universe_id_universes_id_fk" FOREIGN KEY ("universe_id") REFERENCES "public"."universes"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "mcp_oauth_sign_ins" ADD CONSTRAINT "mcp_oauth_sign_ins_user_id_user_id_fk" FOREIGN KEY ("user_id") REFERENCES "public"."user"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
CREATE INDEX "mcp_oauth_sign_ins_expires_idx" ON "mcp_oauth_sign_ins" USING btree ("expires_at");