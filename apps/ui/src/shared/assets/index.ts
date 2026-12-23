import releaseLogo from "./lettuce.svg";
import devLogo from "./lettuce-dev.svg";
import releaseIcon from "./lettuce-icon.svg";
import devIcon from "./lettuce-dev-icon.svg";

export const isDevBuild = import.meta.env.DEV || import.meta.env.VITE_LETTUCE_DEV === "true";
export const lettuceLogo = isDevBuild ? devLogo : releaseLogo;
export const lettuceIcon = isDevBuild ? devIcon : releaseIcon;
