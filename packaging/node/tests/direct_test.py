import importlib.util
import os
from pathlib import Path
import tempfile
import sys
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('duo_direct',Path(__file__).resolve().parents[1]/'direct.py')
d = importlib.util.module_from_spec(spec)
sys.modules['duo_direct']=d
spec.loader.exec_module(d)


class Router:
    def __init__(self):
        self.lanaddr='192.168.1.3'
        self.ip='88.15.5.51'
        self.mapping=None
        self.actions=[]
        self.remaining=600

    def discover(self):return 1
    def selectigd(self):pass
    def externalipaddress(self):return self.ip
    def getspecificportmapping(self,port,proto):return self.mapping

    def addportmapping(self,port,proto,addr,inside,name,remote,seconds):
        self.actions.append(('add',port,proto,addr,inside,name,remote,seconds))
        self.mapping=(addr,inside,name,True,self.remaining)
        return True

    def deleteportmapping(self,port,proto):
        self.actions.append(('remove',port,proto))
        self.mapping=None
        return True


class DirectTest(unittest.TestCase):
    def test_scoped_local_alias(self):
        for ip in ['0.0.0.0','192.168.1.255','10.0.0.0','127.0.0.1','169.254.1.1','100.64.1.3','1.1.1.1','172.32.0.1']:
            self.assertIsNone(d.lan_ip(ip))
        lan=d.lan_url(self.binding,'192.168.1.12').split('/')[2].split(':')[0]
        self.assertTrue(lan.endswith('.'+self.binding.zone))
        self.assertNotEqual(lan,d.lan_url(self.binding,'192.168.1.13').split('/')[2].split(':')[0])
        valid=d.proxy_config(self.info['host'],'/chain','/key',lan)
        self.assertIn(lan+' 1;',valid)
        for name in ['private.local','other.'+self.binding.zone,lan+';extra',lan.replace(self.binding.zone.split('.')[0],'0'*32)]:
            with self.assertRaises(d.Unavailable):d.proxy_config(self.info['host'],'/chain','/key',name)

    def setUp(self):
        self.binding=d.Binding('00000000-0000-4000-8000-000000000001','http://127.0.0.1:3000','A'*43)
        self.router=Router()
        self.lease=d.PortLease(self.binding,32443,lambda:self.router)
        host='88-15-5-51.'+self.binding.zone
        self.info={'ipv4':self.router.ip,'zone':self.binding.zone,'host':host,'serverId':self.binding.server,
                   'origin':'https://'+host+':32443','port':32443}
    def test_scoped_name_and_port(self):
        self.assertEqual(d.validate(self.binding,self.info),self.info['origin'])
        for key,val in (('port',22),('host','other.test'),('ipv4','127.0.0.1'),('zone','other.play.duomusic.net'),('serverId','other')):
            with self.assertRaises(d.Unavailable):d.validate(self.binding,dict(self.info,**{key:val}))
        self.assertNotIn(self.binding.credential,repr(self.binding))

    def test_address_negotiation_uses_ipv4_and_keeps_the_issuer_hostname(self):
        with patch.object(d.http.client,'HTTPSConnection') as connect:
            response=connect.return_value.getresponse.return_value
            response.status=200
            response.read.return_value=b'{"ok":true}'
            self.assertTrue(d.exchange(self.binding,'plan')['ok'])
            connect.assert_called_once_with('api.duomusic.net', timeout=12,
                                            source_address=('0.0.0.0',0))
            connect.return_value.close.assert_called_once()

    def test_temporary_mapping_then_release(self):
        self.lease.update(self.router.ip)
        self.lease.update(self.router.ip)
        self.assertEqual(self.router.actions,[('add',32443,'TCP',self.router.lanaddr,32443,self.lease.label,'',600)])
        self.lease.next_attempt=0
        self.lease.update(self.router.ip)
        self.assertEqual(len(self.router.actions),2)
        self.lease.close()
        self.assertEqual(self.router.actions[-1],('remove',32443,'TCP'))

    def test_foreign_port_not_modified(self):
        other=('192.168.1.11',32443,'other',True,120)
        self.router.mapping=other
        with self.assertRaises(d.Unavailable):self.lease.update(self.router.ip)
        self.lease.close()
        self.assertFalse(self.router.actions)
        self.router.mapping=None
        self.lease.update(self.router.ip)
        self.router.mapping=other
        self.lease.close()
        self.assertEqual(self.router.mapping,other)
        self.assertEqual(len(self.router.actions),1)

    def test_private_upstream_and_permanent_mapping_refused(self):
        self.router.ip='100.64.0.5'
        with self.assertRaises(d.Unavailable):self.lease.update('88.15.5.51')
        self.assertFalse(self.router.actions)
        self.router.ip='88.15.5.51'
        self.router.remaining=0
        with self.assertRaises(d.Unavailable):self.lease.update(self.router.ip)
        self.assertEqual(self.router.actions[-1][0],'remove')

    def test_no_upnp_without_explicit_opt_in(self):
        events=[]
        def fake(link,action,**kw):
            events.append(action)
            return dict(self.info,published=action=='publish')
        with tempfile.TemporaryDirectory() as temp,patch.object(d,'binding',return_value=self.binding),\
             patch.object(d,'exchange',side_effect=fake),patch.object(d,'certificate',return_value=('a','b')),\
             patch.object(d,'verify_self'),patch.object(d.DirectService,'set_proxy'),\
             patch.object(d,'STATE',Path(temp)/'origin'),patch.dict(os.environ,DUOMUSIC_UPNP='false'),patch.object(d,'PortLease') as lease:
            service=d.DirectService()
            service.tick()
            self.assertEqual(d.STATE.read_text().strip(),self.info['origin'])
            lease.assert_not_called()
            service.close()
            self.assertFalse(d.STATE.exists())
            self.assertEqual(events,['plan','prepare','publish','withdraw'])

    def test_wrong_acme_name_stops_before_dns_access(self):
        with patch.object(d,'binding',return_value=self.binding),patch.dict(os.environ,CERTBOT_IDENTIFIER='wrong.play.duomusic.net'),\
             patch.object(d,'exchange') as post:
            with self.assertRaises(d.Unavailable):d.proof('challenge')
            post.assert_not_called()


if __name__=='__main__':unittest.main()
