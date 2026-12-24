const input = document.querySelector("#token");
const submit = document.querySelector("#submit");
const retry = document.querySelector("#retry");
const refresh = document.querySelector("#refresh");
const idOutput = document.querySelector("#id");
const status = document.querySelector("#status");
const key = "cyberdeck-status-bridge-last-id-v2";
const retryMs = 10 * 60_000;
let id = sessionStorage.getItem(key);
let allowNew = !id;
let allowRetry = Boolean(id);
const recent = () => id && Date.now() - Number(id.slice(0, 13)) < retryMs;
let busy = false;

function renderButtons() {
  idOutput.textContent = id ?? "None";
  refresh.disabled = busy || !id;
  submit.disabled = busy || !allowNew;
  retry.disabled = busy || !allowRetry;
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
  if (response.status === 404) {
    allowRetry = Boolean(recent());
    allowNew = !allowRetry;
    throw new Error(allowRetry
      ? "No result yet. Retry the same request."
      : "This request is no longer available. Start a new one if needed.");
  }
  if (response.status === 410) {
    allowRetry = false;
    allowNew = true;
    throw new Error("This request is too old to retry. Start a new one if needed.");
  }
  if (response.status === 400 && (await response.json()).error === "clock-ahead") {
    allowRetry = false;
    allowNew = true;
    throw new Error("This device’s clock is ahead of the queue. Check its time, then start a new request.");
  }
  if (!response.ok) throw new Error("Queue returned HTTP " + response.status + ".");
  return response.json();
}

function show(job) {
  allowRetry = false;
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
  id = Date.now() + "-" + crypto.randomUUID();
  sessionStorage.setItem(key, id);
  allowNew = false;
  allowRetry = true;
  renderButtons();
  return request("POST", "/v1/jobs", { id });
}));
retry.addEventListener("click", () => run(() => request("POST", "/v1/jobs", { id })));
refresh.addEventListener("click", () => run(() => request("GET", "/v1/jobs/" + encodeURIComponent(id))));
renderButtons();
