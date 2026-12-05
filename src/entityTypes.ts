// Navigation targets of the entity detail view. The wire-model types it
// displays are generated from the Rust models into `bindings.ts`.

export type EntityType = "artist" | "release_group" | "recording";

export type DetailNav = {
  type: EntityType;
  id: string;
};
