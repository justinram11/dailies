import { createContext, useContext } from "react";
import type { Backend, LooksView } from "./api";

export interface PhoneCtx {
  backend: Backend;
  looks: LooksView | null;
}

export const PhoneContext = createContext<PhoneCtx | null>(null);

export function usePhone(): PhoneCtx {
  const c = useContext(PhoneContext);
  if (!c) throw new Error("PhoneContext missing");
  return c;
}
