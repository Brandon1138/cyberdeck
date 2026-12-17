const input = document.querySelector("#token");
const submit = document.querySelector("#submit");
const refresh = document.querySelector("#refresh");
const idOutput = document.querySelector("#id");
const status = document.querySelector("#status");
const key = "cyberdeck-status-bridge-last-id";
let id = sessionStorage.getItem(key);
let allowNew = !id;
let busy = false;

function renderButtons() {
  idOutput.textContent = id ?? "None";
  refresh.disabled = busy || !id;
  submit.disabled = busy;
  submit.textContent = allowNew ? "Request status" : "Resend same request";
}

async function request(method, path, body) {
  const credential = input.value.trim();
  if (!/^[a-f0-9]{64}$/.test(credential)) throw new Error("Enter the dispatcher token.");
  const response = await fetch(path, {
    method, redirect: "error", cache: "no-store", credentials: "omit",
    signal: AbortSignal.timeout(8000),
    headers: { authorization: "Bearer " + credential, "content-type": "application/json" },
    body: body && JSON.stringify(body),
  });
  if (response.status === 401) throw new Error("The dispatcher token was rejected.");
  if (response.status === 404) throw new Error("Request not found. If it was just sent, resend the same request.");
  if (!response.ok) throw new Error("Queue returned HTTP " + response.status + ".");
  return response.json();
}

function show(job) {
  allowNew = ["complete", "expired"].includes(job.state);
  if (job.state === "queued") {
    status.textContent = "Queued. The Mac worker has not picked this up.";
  } else if (job.state === "running") {
    status.textContent = "Picked up. Waiting for the broker result.";
  } else if (job.state === "expired") {
    status.textContent = "Expired without a result. It will not be retried automatically.";
  } else if (job.state === "complete") {
    const result = job.result;
    status.textContent = result.status === "ok"
      ? "Observed " + result.observedAt + ": " + result.nonterminal + " nonterminal, " + result.terminal + " terminal."
      : "The Mac worker responded, but Cyberdeck’s broker snapshot was unavailable.";
  } else {
    status.textContent = "Unknown queue state.";
  }
}

async function run(action) {
  if (busy) return;
  busy = true;
  renderButtons();
  try {
    show(await action());
  } catch (error) {
    status.textContent = error instanceof TypeError || error.name === "TimeoutError"
      ? "Could not reach the queue. Try again with the same request ID."
      : error.message;
  } finally {
    busy = false;
    renderButtons();
  }
}

submit.addEventListener("click", () => run(() => {
  if (allowNew) {
    id = crypto.randomUUID();
    sessionStorage.setItem(key, id);
    allowNew = false;
    renderButtons();
  }
  return request("POST", "/v1/jobs", { id });
}));
refresh.addEventListener("click", () => run(() => request("GET", "/v1/jobs/" + encodeURIComponent(id))));
renderButtons();
