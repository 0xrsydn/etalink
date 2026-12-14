// Provision the Etalink R2 bucket declaratively with Alchemy.
//
//   bun install
//   bun alchemy plan     # show the diff
//   bun alchemy deploy   # apply it after approval
//
// The desired state lives in bucket.json and is shared with cf.sh, so both
// paths create the same bucket. State is kept on disk in .alchemy/ by default;
// switch to Cloudflare.state() to keep it in your Cloudflare account instead.
import * as Alchemy from "alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
import * as State from "alchemy/State";
import * as Effect from "effect/Effect";

import config from "./bucket.json" with { type: "json" };

if (config.publicAccess !== false) {
  // Etalink serves every file through its own viewer; a public bucket
  // would bypass withdrawal, deletion, and the sandbox headers.
  throw new Error("publicAccess must be false for Etalink buckets");
}

export default Alchemy.Stack(
  "EtalinkR2",
  {
    providers: Cloudflare.providers(),
    state: State.localState(),
  },
  Effect.gen(function* () {
    const bucket = yield* Cloudflare.R2.Bucket("Backup", {
      name: config.name,
      locationHint: config.locationHint as Cloudflare.R2.Bucket.Location,
      storageClass: config.storageClass as Cloudflare.R2.Bucket.StorageClass,
      publicAccess: false,
      lifecycleRules: [
        {
          id: "abort-stale-multipart",
          abortMultipartUploadsTransition: {
            condition: {
              type: "Age",
              maxAge: config.abortIncompleteMultipartUploadsAfterDays * 86400,
            },
          },
        },
      ],
    });
    return { bucketName: bucket.bucketName };
  }),
);
