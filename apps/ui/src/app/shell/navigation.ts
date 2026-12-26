export const destinations = {
  chats: "/",
  groups: "/groups",
  discover: "/discover",
  library: "/library",
  settings: "/settings",
} as const;

export type Destination = keyof typeof destinations;

export function isPrimaryPage(pathname: string): boolean {
  return Object.entries(destinations).some(([id, path]) => id !== "settings" && path === pathname);
}

/** The destination a path belongs to, or null for editors that open from several of them. */
export function destinationOf(pathname: string): Destination | null {
  if (["/characters/", "/personas/", "/creator"].some((path) => pathname.startsWith(path))) return null;
  return (
    (Object.keys(destinations) as Destination[]).find(
      (id) => id !== "chats" && (pathname === destinations[id] || pathname.startsWith(`${destinations[id]}/`)),
    ) ?? "chats"
  );
}
