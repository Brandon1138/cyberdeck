import test from "node:test";
import assert from "node:assert/strict";
import { createGitHub } from "./pilot-github.mjs";

const packet={id:"example",seq:1,status:"reply",text:"@owner <script>\n```"};
const page = nodes=>({nodes,pageInfo:{hasNextPage:false}});
function fixture() {
  const author={databaseId:42};
  const item={id:"I_key",number:3,state:"OPEN",author,title:"501 pilot example",body:"{}",createdAt:"2026-01-02T03:04:05Z",
    lastEditedAt:null,comments:page([])};
  const repo={databaseId:123,nameWithOwner:"login/q",isPrivate:true,visibility:"PRIVATE",owner:author,
    isArchived:false,hasIssuesEnabled:true,issue:item,issues:page([item])};
  const state={data:{viewer:{...author},repository:repo},posts:0,closes:0};
  const run=async(args,raw)=>{
    assert.deepEqual(args,["api","graphql","--hostname","github.com","--input","-"]);
    const {query,variables}=JSON.parse(raw);
    if(query.startsWith("query")) {
      assert.equal(variables.owner,"login"); assert.equal(variables.name,"q");
      return {data:state.data,errors:state.errors};
    }
    assert.equal(variables.id,item.id);
    if(query.includes("addComment")) {
      state.posts++;
      item.comments.nodes.push({body:variables.body,author,lastEditedAt:null});
      if(state.losePost) throw new Error("lost");
      return {data:{addComment:{subject:{id:item.id}}}};
    }
    assert.ok(query.includes("closeIssue"));
    state.closes++;item.state="CLOSED";
    if(state.loseClose) throw new Error("lost");
    return {data:{closeIssue:{issue:item}}};
  };
  return {state,repo,item,api:createGitHub({run,repo:"login/q",repoId:123,ownerId:42,ghPath:"/example/gh"})};
}

test("every operation checks private repository identity, owner and viewer",async()=>{
  for (const change of [{isPrivate:false},{visibility:"PUBLIC"},{databaseId:124},{nameWithOwner:"login/other"},
    {owner:{databaseId:7}},{hasIssuesEnabled:false},{isArchived:true}]) {
    const {api,repo,state}=fixture();
    const [issue]=await api.list();
    Object.assign(repo,change);
    for(const run of [api.verify,api.list,()=>api.check(issue),()=>api.publish(issue,packet,true)]) await assert.rejects(run);
    assert.equal(state.posts,0);
  }
  const {api,state}=fixture();
  state.errors=[{}]; await assert.rejects(api.verify);
  state.errors=undefined; state.data.viewer.databaseId++; await assert.rejects(api.list);
});

test("edits, changed identity, truncated pages and foreign authors fail closed",async()=>{
  for(const delta of [{lastEditedAt:"yesterday"},{author:{databaseId:9}},{id:"changed"},
    {title:"changed"},{body:"changed"},{number:10},{createdAt:"changed"},{state:"CLOSED"}]){
    const {api,item,state}=fixture();
    const [issue]=await api.list();
    await api.check(issue);
    Object.assign(item,delta);
    if(delta.lastEditedAt||delta.author)assert.deepEqual(await api.list(),[]);
    await assert.rejects(api.check(issue));
    await assert.rejects(api.publish(issue,packet,true));
    assert.equal(state.posts,0);
  }
  const {api,repo,item}=fixture();
  const [issue]=await api.list();
  repo.issues.pageInfo.hasNextPage=true;
  await assert.rejects(api.list());
  item.comments.pageInfo.hasNextPage=true;
  await assert.rejects(api.publish(issue,packet,false));
});

test("escaped reply and close survive both ambiguous HTTP responses",async()=>{
  const {api,item,state}=fixture();
  const [issue]=await api.list();
  state.losePost=true;
  await assert.rejects(api.publish(issue,packet,true));
  assert.equal(state.posts,1);
  const body=item.comments.nodes[0].body;
  assert.ok(!body.includes("@") && !body.includes("<") && body.split("```").length===3);
  assert.deepEqual(JSON.parse(body.split("```json\n")[1].split("\n```")[0]),packet);
  state.loseClose=true;
  await assert.rejects(api.publish(issue,packet,true));
  await api.publish(issue,packet,true);
  assert.deepEqual([state.posts,state.closes],[1,1]);
});

test("edited or non-owner copies cannot stand in for the intended response",async()=>{
  const {api,item,state}=fixture();
  const [issue]=await api.list();
  await api.publish(issue,packet,false);
  item.comments.nodes[0].author={databaseId:1};
  await api.publish(issue,packet,false);
  item.comments.nodes[1].lastEditedAt="changed";
  await api.publish(issue,packet,true);
  assert.deepEqual([state.posts,state.closes],[3,1]);
});
