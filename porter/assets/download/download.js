// The download page: pick an instance, give S2 tokens, and get the links to
// its packages. Porter works out which packages the tokens name
// (GET download/{instance}?tokens=…); nothing here looks for what's stored.

const $ = (id) => document.getElementById(id);
const instanceSelect = $("instance");
const tokensInput = $("tokens");

// The page's own URL keeps what was asked for, to come back to or share
const params = new URLSearchParams(location.search);
let current = null; // the last list Porter gave
let asked = 0; // to drop answers to questions since replaced

function remember() {
    const query = new URLSearchParams();
    if (instanceSelect.value) query.set("instance", instanceSelect.value);
    if (tokensInput.value.trim()) query.set("tokens", tokensInput.value.trim());
    const search = query.toString();
    history.replaceState(null, "", search ? `?${search}` : location.pathname);
}

function listUrl(format) {
    const query = new URLSearchParams({ tokens: tokensInput.value });
    if (format) query.set("format", format);
    return new URL(`download/${encodeURIComponent(instanceSelect.value)}?${query}`, location.href);
}

function describe(input) {
    if (input.problem) return { text: input.problem, problem: true };
    const level = `L${input.level} cell ${input.cell}`;
    if (input.packages === 0) return { text: `${level}: listed already` };
    if (input.packages === 1) return { text: `${level}: 1 package` };
    return { text: `${level}: ${input.packages.toLocaleString()} packages` };
}

function render(list) {
    current = list;
    const results = $("results");
    results.hidden = list.inputs.length === 0;
    const count = list.packages.length;
    $("summary").textContent = count === 1 ? "1 package" : `${count.toLocaleString()} packages`;

    // What each thing given was taken as, where that's worth saying: a
    // problem, or a cell that isn't simply one package
    const inputs = $("inputs");
    inputs.replaceChildren();
    for (const input of list.inputs) {
        if (!input.problem && input.packages === 1 && input.cell === input.input.toLowerCase()) continue;
        const { text, problem } = describe(input);
        const item = document.createElement("li");
        const code = document.createElement("code");
        code.textContent = input.input;
        item.append(code, ` → ${text}`);
        if (problem) item.className = "problem";
        inputs.append(item);
    }

    $("have-packages").hidden = count === 0;
    const packages = $("packages");
    const items = list.packages.map((p) => {
        const item = document.createElement("li");
        const link = document.createElement("a");
        link.href = p.url;
        link.textContent = p.file;
        item.append(link);
        return item;
    });
    packages.replaceChildren(...items);

    $("as-text").href = listUrl("txt");
    // One tile: a command for it alone. More: tools reading the saved list.
    // A URL ends in its archive's name, so each tool names the file from it,
    // and resumes it when run again.
    const single = count === 1;
    $("tool-intro").textContent = single
        ? "To download this tile:"
        : "To download these tiles from the downloaded list:";
    const commands = single
        ? [`curl -f -C - -O "${list.packages[0].url}"`, `wget -c "${list.packages[0].url}"`]
        : ["xargs -n 1 -P 4 curl -fsS -C - -O < urls.txt", "wget -c -i urls.txt", "aria2c -c -i urls.txt"];
    $("commands").replaceChildren(
        ...commands.map((command) => {
            const pre = document.createElement("pre");
            pre.textContent = command;
            return pre;
        }),
    );
}

async function update() {
    remember();
    const tokens = tokensInput.value.trim();
    if (!instanceSelect.value || !tokens) {
        current = null;
        $("results").hidden = true;
        return;
    }
    const mine = ++asked;
    try {
        const response = await fetch(listUrl());
        if (!response.ok) throw new Error(`${response.status}`);
        const list = await response.json();
        if (mine === asked) render(list);
    } catch (e) {
        if (mine !== asked) return;
        render({ packages: [], inputs: [{ input: tokens, packages: 0, problem: `couldn't be listed (${e.message})` }] });
    }
}

function urls() {
    return current ? current.packages.map((p) => p.url).join("\n") + "\n" : "";
}

$("save").addEventListener("click", () => {
    const blob = new Blob([urls()], { type: "text/plain" });
    const link = document.createElement("a");
    link.href = URL.createObjectURL(blob);
    link.download = "urls.txt";
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 1000);
});

$("copy").addEventListener("click", async () => {
    const text = urls();
    try {
        await navigator.clipboard.writeText(text);
    } catch {
        // Without a secure context (http:// on another host), the clipboard
        // isn't offered to pages: copy from a selection instead
        const area = document.createElement("textarea");
        area.value = text;
        document.body.append(area);
        area.select();
        document.execCommand("copy");
        area.remove();
    }
    $("copied").hidden = false;
    setTimeout(() => ($("copied").hidden = true), 1500);
});

let typing;
tokensInput.addEventListener("input", () => {
    clearTimeout(typing);
    typing = setTimeout(update, 250);
});
instanceSelect.addEventListener("change", update);

async function start() {
    tokensInput.value = params.get("tokens") ?? "";
    let instances = [];
    try {
        instances = await (await fetch("download/instances.json")).json();
    } catch {
        // Shown as no datasets
    }
    if (instances.length === 0) {
        instanceSelect.append(new Option("No datasets to download from", ""));
        instanceSelect.disabled = true;
        tokensInput.disabled = true;
        return;
    }
    for (const instance of instances) {
        const label = instance.description ? `${instance.description} (${instance.id})` : instance.id;
        instanceSelect.append(new Option(label, instance.id));
    }
    const wanted = params.get("instance");
    if (instances.some((i) => i.id === wanted)) instanceSelect.value = wanted;
    update();
}

start();
