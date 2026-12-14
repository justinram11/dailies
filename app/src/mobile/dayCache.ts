import type { DayView } from "./api";

/** Days loaded this session, for the player's next/previous clip. */
export const dayCache = new Map<string, DayView>();
