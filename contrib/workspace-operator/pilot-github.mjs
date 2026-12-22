import { execFile } from "node:child_process";

const account = `viewer { databaseId }
  repository(owner:$owner, name:$name) {
    databaseId nameWithOwner isPrivate visibility isArchived hasIssuesEnabled
    owner { ... on User { databaseId } }`;
const fields = "id number state title body createdAt lastEditedAt author { ... on User { databaseId } }";
const comments = `comments(first:100) {
  nodes { body lastEditedAt author { ... on User { databaseId } } }
  pageInfo { hasNextPage }
}`;
const post = `mutation($id:ID!, $body:String!) {
  addComment(input:{subjectId:$id,body:$body}) { subject { id } }
}`;
const finish = `mutation($id:ID!) {
  closeIssue(input:{issueId:$id}) { issue { id state } }
}`;

function requireOk(ok) {
  if (!ok) throw new Error("Unverified queue response");
}
function page(connection) {
  requireOk(connection?.pageInfo?.hasNextPage === false && Array.isArray(connection.nodes));
  return connection.nodes;
}
function normalize(node, ownerId) {
  if (!node || node.author?.databaseId !== ownerId || node.lastEditedAt !== null ||
      !Number.isSafeInteger(node.number) || node.number < 1 || typeof node.id !== "string" ||
      !node.id || typeof node.title !== "string" || typeof node.body !== "string" ||
      typeof node.createdAt !== "string") return null;
  return {number:node.number,issueId:node.id,authorId:ownerId,title:node.title,body:node.body,createdAt:node.createdAt};
}

function execute(path, args, stdin) {
  return new Promise((resolve,reject) => {
    const fail = () => reject(new Error("GitHub CLI unavailable"));
    const child = execFile(path,args,{
      shell:false, timeout:15_000, maxBuffer:8 * 1024 * 1024, encoding:"utf8",
      env:{ ...process.env, GH_PROMPT_DISABLED:"1", GH_NO_UPDATE_NOTIFIER:"1" },
    },(error,stdout) => {
      if (error) return fail();
      try { resolve(JSON.parse(stdout)); } catch { fail(); }
    });
    child.stdin.on("error",fail);
    child.stdin.end(stdin);
  });
}

export function createGitHub({repo,repoId,ownerId,ghPath,run}) {
  requireOk(/^[a-zA-Z0-9-]+\/[a-zA-Z0-9_.-]+$/.test(repo) &&
    [repoId,ownerId].every(n => Number.isSafeInteger(n) && n > 0) && ghPath?.startsWith("/"));
  const [owner,name] = repo.split("/");
  async function graphql(query,variables) {
    const args = ["api","graphql","--hostname","github.com","--input","-"];
    const input = JSON.stringify({query,variables});
    const result = run ? await run(args,input) : await execute(ghPath,args,input);
    requireOk(result?.data && !result.errors);
    return result.data;
  }
  async function read(selection = "", number) {
    const args = number === undefined ? "" : ", $number:Int!";
    const data = await graphql(`query($owner:String!, $name:String!${args}) {
      ${account} ${selection} } }`, {owner,name,number});
    const r = data.repository;
    requireOk(data.viewer?.databaseId === ownerId && r?.owner?.databaseId === ownerId &&
      r.databaseId === repoId && r.nameWithOwner?.toLowerCase() === repo.toLowerCase() &&
      r.isPrivate === true && r.visibility === "PRIVATE" && r.isArchived === false && r.hasIssuesEnabled === true);
    return r;
  }
  async function current(issue,withComments = false) {
    const r = await read(`issue(number:$number) { ${fields} ${withComments ? comments : ""} }`,issue.number);
    const fresh = normalize(r.issue,ownerId);
    requireOk(fresh && Object.keys(fresh).every(k => fresh[k] === issue[k]));
    return r.issue;
  }
  return {
    async verify() { await read(); },
    async list() {
      const r = await read(`issues(first:100,states:[OPEN],orderBy:{field:CREATED_AT,direction:ASC}) {
        nodes { ${fields} } pageInfo { hasNextPage }
      }`);
      return page(r.issues).filter(n => n?.state === "OPEN").map(n => normalize(n,ownerId)).filter(Boolean);
    },
    async check(issue) {
      requireOk((await current(issue)).state === "OPEN");
    },
    async publish(issue,packet,close) {
      const safe = JSON.stringify(packet,null,2).replace(/[<>`@]/g, c =>
        "\\u" + c.charCodeAt(0).toString(16).padStart(4,"0"));
      requireOk(safe.length <= 20_000);
      const body = "501 relay\n\n```json\n" + safe + "\n```";
      const id = issue.issueId;
      const has = node => page(node.comments).some(c =>
        c?.author?.databaseId === ownerId && c.lastEditedAt === null && c.body === body);
      const node = await current(issue,true);
      if (node.state === "CLOSED" && close && has(node)) return;
      // The operator closed the issue before this packet was published. Never
      // reopen it or comment on it; let the relay record the withdrawal.
      if (node.state === "CLOSED") throw Object.assign(new Error("Issue closed before publish"),{code:"ISSUE_CLOSED"});
      requireOk(node.state === "OPEN");
      if (!has(node)) {
        const result = await graphql(post,{id,body});
        requireOk(result.addComment?.subject?.id === id);
      }
      if (close) {
        const verified = await current(issue,true);
        requireOk(has(verified));
        if (verified.state === "CLOSED") return;
        requireOk(verified.state === "OPEN");
        const result = await graphql(finish,{id});
        requireOk(result.closeIssue?.issue?.id === id && result.closeIssue.issue.state === "CLOSED");
      }
    },
  };
}
