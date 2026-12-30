import "./styles/index.css";
import { logUncaughtErrors } from "./api/error-log";
import { bootstrap, renderLastResort } from "./app/bootstrap/bootstrap";

const container = document.getElementById("root");
if (!container) throw new Error("index.html has no #root element");
logUncaughtErrors();
bootstrap(container).catch((error: unknown) => renderLastResort(container, error));
