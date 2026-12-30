import { expect, it } from "vitest";
import { ApiFailure } from "@/api/client";
import { createI18n } from "@/shared/i18n";
import { errorMessage } from "./error-message";

const t = (await createI18n("en")).getFixedT("en", "common");

it("points at the system password store when a key could not be saved", () => {
  const store = "Your system's password store didn't open. Look for its password window, then try again.";
  expect(errorMessage(t, new ApiFailure("unavailable", "private", { type: "credential_store_unavailable" }))).toBe(store);
  expect(errorMessage(t, new ApiFailure("unavailable", "private", { type: "speech", failure: { type: "secret_store_unavailable" } }))).toBe(store);
  expect(errorMessage(t, new ApiFailure("unavailable", "private", null))).toBe("It isn't available right now.");
  expect(errorMessage(t, new Error("private"))).toBe("The app ran into an internal error.");
});
