import { strict as assert } from 'node:assert';
import test from 'node:test';
import { queuedCoordinator } from './wake.mjs';

test('a durable wake is only a deployment-scoped hint and failed ticks retry', async () => {
  const hints=[], requests=[];
  let unavailable=true, busy=true;
  const topic='test-wake',deployment='dpl_fixture';
  const client=queuedCoordinator({topic,deployment,queue:{async send(name,body,options){
    assert.equal(name,topic);
    assert.deepEqual(body,{version:1,deployment});
    assert.equal(options.retentionSeconds,600);
    if(unavailable){unavailable=false;throw Error('queue acknowledgement lost');}
    hints.push(body);
  }},invoke:async input=>{
    requests.push(input);
    if(input.request.type==='tick'){
      if(busy){busy=false;return {code:1,document:{version:1,status:'store_busy'}};}
      return {code:0,document:{version:1,status:'idle'}};
    }
    return {code:0,document:{version:1,status:'task_submitted',task_id:'fixture'}};
  }});
  const submit=()=>client.fetch(new Request('https://coordinator.example/operator/submit',{method:'POST',body:'{}'}));
  assert.equal((await submit()).status,503);
  assert.equal((await submit()).status,200);
  assert.equal(hints.length,1);
  assert.equal((await client.fetch(new Request('https://coordinator.example/tick',{method:'POST',body:'{}'}))).status,404);
  await client.consume({...hints[0],task:'unexpected'},{topicName:topic});
  await client.consume({...hints[0],deployment:'dpl_other'},{topicName:topic});
  await client.consume(hints[0],{topicName:'wrong'});
  assert.equal(requests.length,2);
  await assert.rejects(client.consume(hints[0],{topicName:topic}),/store_busy/);
  await client.consume(hints[0],{topicName:topic});
  assert.equal(requests.length,4);
  assert.deepEqual(requests[3],{version:1,request:{type:'tick'}});
});
