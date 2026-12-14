import { useEffect, useState } from "react";
import type { Backend, LooksView } from "./api";
import { PhoneContext } from "./context";
import { DayScreen } from "./DayScreen";
import { DaysScreen } from "./DaysScreen";
import { ExportsScreen } from "./ExportsScreen";
import { PlayerScreen } from "./PlayerScreen";
import { useRoute } from "./router";
import { SearchScreen } from "./SearchScreen";

export function App({ backend }: { backend: Backend }) {
  const route = useRoute();
  const [looks, setLooks] = useState<LooksView | null>(null);

  useEffect(() => {
    backend
      .looks()
      .then(setLooks)
      .catch(() => {});
  }, [backend]);

  // Each screen keeps its own scroll; the player is a full-screen layer over the list
  // below it, so going back to the day lands where you were.
  return (
    <PhoneContext.Provider value={{ backend, looks }}>
      {route.name === "days" && <DaysScreen />}
      {route.name === "search" && <SearchScreen q={route.q} />}
      {route.name === "exports" && <ExportsScreen />}
      {route.name === "day" && <DayScreen date={route.date} />}
      {route.name === "clip" && <PlayerScreen key={route.id} id={route.id} startAt={route.t} />}
    </PhoneContext.Provider>
  );
}
