import { useNavigate } from "@tanstack/react-router";

export function useOpenLoraLibrary() {
  const navigate = useNavigate();
  return () => void navigate({ to: "/settings/$section", params: { section: "imageGeneration" }, search: { localImageView: "loras" } });
}
