import test from 'node:test'
import assert from 'node:assert/strict'
import {randomUUID} from 'node:crypto'
import {openLedger} from './pilot-ledger.mjs'
import {createRelay,reply} from './pilot-core.mjs'
import { createDeliveryWindow } from './pilot-delivery-window.mjs'
import {createGitHub} from './pilot-github.mjs'

const heldId=randomUUID()
const {activeQueue,liveOnly,summarizeQueue}=createDeliveryWindow({through:59,previous:[heldId]})
const ownerId=42
const now=Date.now()
const config={ownerId,armedAt:now-86400000}
function make(number=60,id=randomUUID(),target='strigoi',age=0){
  const cmd={id,action:'message',kind:'cyberdeck-pilot-v1',target,text:'Fixture only'}
  return {number,issueId:'node-'+number,authorId:ownerId,title:'501 pilot '+id,body:JSON.stringify(cmd),createdAt:new Date(now-age).toISOString()}
}
function mock(t, opts={}){
 const x={clock:now,items:opts.items??[make()],sends:0,log:[],published:[],state:'available',checked:0,
   checkOK:true,status:'accepted',publication:true,real:openLedger(':memory:')}
 t.after(()=>x.real.close())
 x.id=JSON.parse(x.items[0].body).id
 x.api={async list(){return x.items},async check(){x.checked++;if(!x.checkOK)throw Error('verification refused')},async publish(issue,packet,final){
  if(opts.closed)throw Object.assign(Error('closed'),{code:'ISSUE_CLOSED'})
  if(!x.publication)throw Error('offline')
  x.published.push({...packet,final});x.log.push('posted '+packet.status)
 }}
 x.deck={async availability(){x.log.push('availability');if(x.state==='offline')throw Error('slow');return x.state},
 async send(c,body){x.sends++; x.log.push('send');assert.equal(JSON.parse(x.items[0].body).id,c.id)
    if(opts.timeout)throw Error('interrupted')
    return {id:randomUUID(),status:x.status}}}
 x.ledger=liveOnly(x.real)
 x.start=()=>createRelay({config,ledger:x.ledger,api:activeQueue(x.api),deck:x.deck,clock:()=>x.clock,
  direct:{handles:()=>false,collect:async()=>x.log.push('collect')},replyCommand:'fixture-reply'})
 x.relay=x.start()
 return x
}
test('cutover retains old issues and outbox entries across restart without dispatch', async t => {
  const x = mock(t, {items: [make(13), make(25), make(59), make(62, heldId.toUpperCase())]})
  const originals = x.items.slice(0, 3).map((issue, i) => ({
    issue, command: JSON.parse(issue.body), packet: {seq:i+1, status:'held'},
  }))
  const all = {unfinished: () => originals, pending: () => originals}
  const before = JSON.stringify(originals)
  assert.deepEqual(liveOnly(all).pending(), [])
  assert.deepEqual(liveOnly(all).unfinished(), [])
  assert.deepEqual(summarizeQueue(all).heldRequests, [13,25,59])
  assert.equal(summarizeQueue(all).outbox, 0)
  assert.equal(summarizeQueue(all).heldOutbox.length, 3)
  assert.equal(JSON.stringify(originals), before)
  x.relay.recover()
  await x.relay.tick()
  await x.relay.tick()
  assert.equal(x.checked, 0)
  assert.equal(x.sends, 0)
  assert.deepEqual(x.published, [])
})
test('private delivery window validates its inputs and preserves fresh installs', async () => {
  for (const bad of [null, {}, {through:-1,previous:[]}, {through:1.5,previous:[]},
    {through:1,previous:'x'}, {through:1,previous:['bad']}]) {
    assert.throws(() => createDeliveryWindow(bad), /Invalid private delivery window/)
  }
  const queue = [make(1),make(2)]
  assert.deepEqual(await createDeliveryWindow().activeQueue({list:async()=>queue}).list(),queue)
})
test('receipt is visible before a slow availability call and worker collection',async t=>{
 const x=mock(t);await x.relay.tick()
 assert.deepEqual(x.log,['posted held','collect','availability','send','posted forwarded'])
 assert.match(x.published[0].text,/No read confirmation/)
 assert.equal(x.real.receiptByRequest(x.id).lastProvenStep,'accepted')
 await x.relay.tick();x.relay=x.start();x.relay.recover();await x.relay.tick()
 assert.equal(x.sends,1);assert.equal(x.published.length,2)
})
test('held state queues once and delivers once after release',async t=>{
 const x=mock(t);x.state='held';await x.relay.tick();await x.relay.tick()
 assert.equal(x.sends,0);assert.equal(x.published.length,2)
 x.relay=x.start();x.relay.recover();x.state='available';await x.relay.tick();await x.relay.tick()
 assert.equal(x.sends,1);assert.equal(x.published.at(-1).status,'forwarded')
})
test('inbox-only acceptance stays held, rendered never means read, timeout does not retry',async t=>{
 const x=mock(t);x.state='inbox-only';x.status='rendered';await x.relay.tick();await x.relay.tick()
 assert.equal(x.sends,1);assert.equal(x.published.at(-1).status,'held')
 assert.equal(x.real.receiptByRequest(x.id).lastProvenStep,'queued')
 x.clock+=16*60000;await x.relay.tick();await x.relay.tick()
 assert.equal(x.sends,1);assert.equal(x.published.at(-1).status,'unknown')
 assert(!x.published.at(-1).final)
 reply(x.real,x.id,'reply','Confirmed by recipient')
 await x.relay.tick();assert.equal(x.published.at(-1).status,'reply');assert(x.published.at(-1).final)
 assert.equal(x.real.receiptByRequest(x.id).lastProvenStep,'replied')
})
test('provider completion alone is not an explicit reply',async t=>{
 const x=mock(t);x.status='completed';await x.relay.tick()
 assert.equal(x.real.receiptByRequest(x.id).lastProvenStep,'consumed')
 assert.equal(x.published.at(-1).status,'forwarded')
})
test('lost send receipt stays unknown, no retry after restart',async t=>{
 const x=mock(t,{timeout:true});await x.relay.tick();x.relay=x.start();x.relay.recover()
 await x.relay.tick();assert.equal(x.sends,1);assert.equal(x.published.at(-1).status,'unknown')
})
test('blocked availability, then expiry, does not send stale instructions',async t=>{
 const x=mock(t);x.state='offline';await x.relay.tick();assert.equal(x.published[0].status,'held')
 x.clock+=16*60000;x.state='available';await x.relay.tick();assert.equal(x.sends,0)
 assert.equal(x.published.at(-1).status,'rejected')
})
test('private queue outage never re-enqueues provider delivery',async t=>{
 const x=mock(t);x.publication=false;await x.relay.tick();assert.equal(x.real.pending().length,2)
 x.publication=true;await x.relay.tick();assert.deepEqual(x.published.map(p=>p.seq),[1,2])
 assert.equal(x.sends,1);assert.equal(x.real.pending().length,0)
})
test('identity mismatch, wrong author or changed issue cannot trigger local or remote work',async t=>{
 const x=mock(t);x.checkOK=false;await x.relay.tick()
 assert.equal(x.sends,0);assert.equal(x.published.length,0);assert.equal(x.real.get(x.id),null)
 x.checkOK=true;x.items[0].authorId=143;await x.relay.tick()
 assert.equal(x.sends,0);assert.equal(x.published.length,0)
})
test('previously known request token on a fresh issue stays held',async t=>{
 const x=mock(t,{items:[make(66,heldId)]})
 await x.relay.tick();assert.equal(x.sends,0);assert.equal(x.published.length,0)
})
test('closed issue is audited and never reopened or repeatedly published',async t=>{
 const x=mock(t,{closed:true});x.state='held';await x.relay.tick();await x.relay.tick()
 assert.equal(x.sends,0);assert.equal(x.real.pending().length,0)
 assert(x.real.intakeLog().some(l=>l.outcome==='withdrawn'))
})
test('actual GitHub adapter rejects a closed subject without any mutation',async()=>{
 const issue=make();let calls=0
 const api=createGitHub({repo:'example/test',ownerId,repoId:7,ghPath:'/mock',run:async(_,raw)=>{
  calls++;assert.doesNotMatch(JSON.parse(raw).query,/mutation/)
  return {data:{viewer:{databaseId:ownerId},repository:{owner:{databaseId:ownerId},databaseId:7,nameWithOwner:'example/test',
    isPrivate:true,visibility:'PRIVATE',isArchived:false,hasIssuesEnabled:true,issue:{...issue,id:issue.issueId,author:{databaseId:ownerId},lastEditedAt:null,state:'CLOSED',comments:{nodes:[],pageInfo:{hasNextPage:false}}}}}}
 }})
 await assert.rejects(api.publish(issue,{seq:1,status:'held',text:'demo'},true),{code:'ISSUE_CLOSED'})
 assert.equal(calls,1)
})
