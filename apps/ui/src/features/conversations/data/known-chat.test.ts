import { QueryClient } from "@tanstack/react-query";
import { expect, it } from "vitest";
import { queryKeys } from "@/api/query-keys";
import { knownChat } from "./known-chat";

const cassian = { id: "x1", name: "Cassian", avatar: { url: "asset://cassian" } };
const direct = { id: "c2", title: "Night shift", source: { type: "direct", character_id: "x1" } };
const group = { id: "g1", title: "The crew", source: { type: "group", group_id: "gr" } };

it("knows a chat from the home page, a chat list or a paged list", () => {
  const client = new QueryClient();
  client.setQueryData(queryKeys.home.characters(), [{ character: cassian, latest: { ...direct, id: "c1" } }]);
  client.setQueryData([...queryKeys.conversations.lists(), "recent"], { pages: [{ items: [direct] }], pageParams: [null] });
  client.setQueryData([...queryKeys.conversations.lists(), "groups"], [group]);
  expect(knownChat(client, "c1")).toEqual({ name: "Cassian", avatar: "asset://cassian" });
  expect(knownChat(client, "c2")).toEqual({ name: "Cassian", avatar: "asset://cassian" });
  expect(knownChat(client, "g1")).toEqual({ name: "The crew", avatar: null });
  expect(knownChat(client, "other")).toBeNull();
});

it("does not pass a chat title off as the character's name", () => {
  const client = new QueryClient();
  client.setQueryData([...queryKeys.conversations.lists(), "all"], [direct]);
  expect(knownChat(client, "c2")).toBeNull();
});
