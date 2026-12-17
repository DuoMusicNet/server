#!/usr/bin/env python3
"""DuoMusic direct HTTPS for an already linked music node. Only runs on the node."""
import argparse
import contextlib
import dataclasses
import hashlib
import http.client
import ipaddress
import json
import os
from pathlib import Path
import re
import shlex
import signal
import socket
import sqlite3
import ssl
import subprocess
import sys
import threading
import time
import uuid

ISSUER = 'https://api.duomusic.net'
SUFFIX = 'play.duomusic.net'
ROOT = Path(os.environ.get('DATA_DIR','/var/lib/duomusic-node'))
STATE = Path(os.environ.get('DUOMUSIC_DIRECT_FILE','/run/duomusic-node/direct-origin'))
PORT = int(os.environ.get('DUOMUSIC_DIRECT_PORT','32443'))
BACKEND = os.environ.get('DUOMUSIC_DIRECT_LISTEN','127.0.0.1:3101')
TLS = ROOT / 'direct-tls'
STOP = threading.Event()


class Unavailable(Exception):
    """Only fixed, non-sensitive operator messages are suitable for the journal."""


@dataclasses.dataclass(frozen=True)
class Binding:
    server: str
    origin: str
    credential: str = dataclasses.field(repr=False)

    @property
    def zone(self):
        pin = hashlib.sha256(self.credential.encode()).hexdigest()
        scoped = hashlib.sha256(('duomusic-direct-v1\0'+self.server+'\0'+pin).encode()).hexdigest()
        return scoped[:32]+'.'+SUFFIX


def binding():
    db=ROOT/'core.sqlite'
    if not db.is_file():
        raise Unavailable('Primero inicia el servidor local.')
    with contextlib.closing(sqlite3.connect(db.resolve().as_uri()+'?mode=ro', uri=True, timeout=3)) as c:
        c.execute('PRAGMA trusted_schema=OFF')
        row=c.execute("""SELECT m.value,i.origin,i.secret,i.issuer
            FROM instance_link i JOIN relay_settings r ON r.singleton=i.singleton
            JOIN relay_preferences p ON r.singleton=p.singleton
            JOIN metadata m ON m.key='server_id'
            WHERE i.state='active' AND p.prefer_direct=1""").fetchone()
    if not row:
        raise Unavailable('El propietario debe activar el acceso HTTPS directo desde el panel local.')
    if row[3]!=ISSUER or not re.fullmatch(r'[\w-]{43}', row[2], re.ASCII) or str(uuid.UUID(row[0]))!=row[0]:
        raise Unavailable('Esta vinculación no corresponde al directorio de DuoMusic.')
    return Binding(*row[:3])


def lan_ip(value):
    ip=ipaddress.IPv4Address(value)
    if ip.packed[-1] in (0,255) or not any(ip in ipaddress.ip_network(block) for block in ('10.0.0.0/8','172.16.0.0/12','192.168.0.0/16')):
        return None
    return str(ip)


def lan_url(link, value):
    address=lan_ip(value)
    if not address:return None
    token=hashlib.sha256(f'duomusic-lan-v1:{link.zone}:{address}'.encode()).hexdigest()[:16]
    return f'https://lan-{token}.{link.zone}'+(':'+str(PORT) if PORT!=443 else '')


def exchange(link, action, **fields):
    # No redirect following. Neither the key nor the verification value is
    # placed on the command line, URL or a file in the release directory.
    # The directory derives the A record from the source IP. On dual-stack
    # hosts use IPv4 just for this exchange, keeping hostname verification.
    conn=http.client.HTTPSConnection('api.duomusic.net', timeout=12,
                                    source_address=('0.0.0.0',0))
    try:
        local=None
        preference=os.environ.get('DUOMUSIC_LAN_DIRECT','false').strip()
        if preference not in ('','false') and action in ('plan','prepare','publish'):
            # Reuse the local endpoint of this authenticated connection. An
            # explicit interface must be assigned to this host, never probe it.
            if preference=='auto':
                conn.connect()
                local=lan_ip(conn.sock.getsockname()[0])
            else:
                with contextlib.suppress(ValueError,OSError):
                    ip=lan_ip(preference)
                    if ip:
                        with socket.socket(socket.AF_INET,socket.SOCK_DGRAM) as probe:
                            probe.bind((ip,0))
                            local=ip
            if local:fields['lanIpv4']=local
        payload=json.dumps(dict(fields,serverId=link.server,origin=link.origin,action=action,port=PORT,managedDirect=True))
        conn.request('POST','/v1/nodes/direct',body=payload,headers={
            'Content-Type':'application/json','Authorization':'Bearer '+link.credential})
        result=conn.getresponse()
        if result.status!=200:
            raise Unavailable('El directorio rechazó la operación de ruta directa (HTTP %s).'%result.status)
        value=json.loads(result.read(8192))
        if not isinstance(value,dict):
            raise Unavailable('Respuesta del directorio inválida.')
        if value.get('lanOrigin') and (not local or value['lanOrigin']!=lan_url(link,local)):
            raise Unavailable('La ruta local no corresponde a este nodo.')
        return value
    finally:
        conn.close()


def validate(link, record):
    ip=ipaddress.IPv4Address(record['ipv4'])
    expected=str(ip).replace('.','-')+'.'+link.zone
    url='https://'+expected+(':'+str(PORT) if PORT!=443 else '')
    if (not ip.is_global or ip.is_multicast or record.get('serverId')!=link.server or
            record.get('host')!=expected or record.get('zone')!=link.zone or
            record.get('origin')!=url or record.get('port')!=PORT):
        raise Unavailable('La identidad del nodo o su dirección pública ha cambiado.')
    return url


def proof(command):
    link=binding()
    identifier=os.environ.get('CERTBOT_IDENTIFIER') or os.environ.get('CERTBOT_DOMAIN','')
    if identifier.removeprefix('*.')!=link.zone:
        raise Unavailable('El certificado pertenece a otra vinculación.')
    if command=='cleanup':
        exchange(link,'cleanup')
        return
    value=os.environ.get('CERTBOT_VALIDATION','')
    if not re.fullmatch(r'[A-Za-z0-9_-]{43}',value):
        raise Unavailable('Verificación DNS inválida.')
    exchange(link,'challenge',value=value)
    # Allow for negative responses cached during a previous validation.
    time.sleep(70)


def certificate(link):
    name='node-'+link.zone.split('.')[0]
    params=['--config-dir',str(TLS/'config'),'--work-dir',str(TLS/'work'),'--logs-dir',str(TLS/'logs')]
    live=TLS/'config/live'/name
    chain=live/'fullchain.pem'
    key=live/'privkey.pem'
    if chain.exists() and key.exists():
        valid=subprocess.run(['openssl','x509','-checkend',str(21*86400),'-noout','-in',chain],
                             capture_output=True,timeout=10)
        if valid.returncode==0:
            return chain,key
    if os.environ.get('DUOMUSIC_ACME_ACCEPTED')!='true':
        raise Unavailable('Activa la emisión del certificado en la configuración del conector.')
    TLS.mkdir(mode=0o700,parents=True,exist_ok=True)
    command=shlex.join([sys.executable,str(Path(__file__).resolve())])
    args=['certbot','certonly','--non-interactive','--manual','--preferred-challenges','dns',
          '--manual-auth-hook',command+' challenge','--manual-cleanup-hook',command+' cleanup',
          '--agree-tos','--register-unsafely-without-email','--cert-name',name,'-d','*.'+link.zone,
          '--keep-until-expiring',*params]
    run=subprocess.run(args,timeout=420,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    if run.returncode or not chain.is_file() or not key.is_file():
        raise Unavailable('No se pudo emitir el certificado. Se conserva la pasarela.')
    return chain,key


class PortLease:
    """Only manage one TCP lease for this host and this binding."""
    def __init__(self,link,port,router_factory=None):
        self.label='DuoMusic-'+link.zone[:10]
        self.router_factory=router_factory
        self.port=port
        self.client=None
        self.next_attempt=0
        self.external=None

    def owns(self,row,lan):
        return bool(row and len(row)>=3 and row[0]==lan and int(row[1])==self.port and row[2]==self.label)

    def update(self,ip):
        if self.client and ip==self.external and time.monotonic()<self.next_attempt:
            return
        if self.client and ip!=self.external:
            self.close()
        if self.router_factory is None:
            import miniupnpc
            self.router_factory=miniupnpc.UPnP
        client=self.router_factory()
        client.discoverdelay=1000
        if client.discover()<1:
            raise Unavailable('No se encontró un router UPnP. Se mantiene la pasarela.')
        client.selectigd()
        lan=ipaddress.IPv4Address(client.lanaddr)
        if (not lan.is_private or lan.is_loopback or lan.is_link_local
                or str(client.externalipaddress())!=ip):
            raise Unavailable('La dirección del router no coincide con la observada por la API.')
        existing=client.getspecificportmapping(self.port,'TCP')
        if existing and not self.owns(existing,str(lan)):
            raise Unavailable('El puerto pertenece a otro servicio. No se modificará.')
        if not client.addportmapping(self.port,'TCP',str(lan),self.port,self.label,'',600):
            raise Unavailable('El router rechazó la reserva temporal.')
        self.client=client
        self.external=ip
        row=client.getspecificportmapping(self.port,'TCP')
        if not self.owns(row,str(lan)) or len(row)<5 or not row[3] or not 0<int(row[4])<=600:
            self.close()
            raise Unavailable('El router no ha confirmado una reserva temporal válida.')
        self.next_attempt=time.monotonic()+max(1,min(240,int(row[4])//2))

    def close(self):
        client,self.client=self.client,None
        if client is not None:
            try:
                if self.owns(client.getspecificportmapping(self.port,'TCP'),client.lanaddr):
                    client.deleteportmapping(self.port,'TCP')
            except Exception:
                print('No se pudo retirar la reserva temporal. Comprueba el router.',file=sys.stderr,flush=True)


def atomic(path, text):
    temp=path.with_name(path.name+'.new')
    with temp.open('w') as stream:
        stream.write(text)
        stream.flush()
        os.fsync(stream.fileno())
    temp.replace(path)


def proxy_config(host,chain,key,local=None):
    if local and (not re.fullmatch(r'lan-[0-9a-f]{16}\.[0-9a-f]{32}\.play\.duomusic\.net',local)
                  or local.split('.',1)[1]!=host.partition('.')[2]):
        raise Unavailable('Nombre de red local no válido.')
    hosts=' '.join(filter(None,[host,local]))
    allowed=' '.join(name+' 1;' for name in hosts.split())
    if (not re.fullmatch(r'[0-9-]+\.[0-9a-f]{32}\.play\.duomusic\.net',host) or
            not re.fullmatch(r'127\.0\.0\.1:[1-9]\d{0,4}',BACKEND) or
            not all(re.fullmatch(r'/[A-Za-z0-9_./-]+',str(p)) for p in (chain,key))):
        raise Unavailable('Configuración del proxy no válida.')
    return f"""daemon off;
worker_processes 1;
pid nginx.pid;
error_log stderr crit;
events {{ worker_connections 512; }}
http {{
    access_log off;
    map_hash_bucket_size 128;
    server_names_hash_bucket_size 128;
    server_tokens off;
    client_body_temp_path body;
    proxy_temp_path proxy;
    fastcgi_temp_path fcgi;
    uwsgi_temp_path uwsgi;
    scgi_temp_path scgi;
    map $host $duo_host {{ default 0; {allowed} }}
    map $http_upgrade $duo_conn {{ default upgrade; '' close; }}
    server {{
        listen {PORT} ssl default_server;
        server_name {hosts};
        ssl_certificate {chain};
        ssl_certificate_key {key};
        ssl_protocols TLSv1.2 TLSv1.3;
        client_max_body_size 5m;
        if ($duo_host = 0) {{ return 404; }}
        location / {{
            proxy_pass http://{BACKEND};
            proxy_http_version 1.1;
            proxy_set_header Host $http_host;
            proxy_set_header Upgrade $http_upgrade;
            proxy_set_header Connection $duo_conn;
            proxy_read_timeout 360s;
            proxy_send_timeout 360s;
            proxy_buffering off;
        }}
    }}
}}
"""


def verify_self(host,server_id):
    # Validate the actual certificate, hostname, ID, restricted surface and
    # issuer via the local proxy. Never send a credential on this probe.
    ctx=ssl.create_default_context()
    for _ in range(15):
        if STOP.is_set():break
        try:
            https=http.client.HTTPSConnection(host,PORT,timeout=4,context=ctx)
            try:
                https.sock=ctx.wrap_socket(socket.create_connection(('127.0.0.1',PORT),timeout=4),server_hostname=host)
                https.request('GET','/api/v1')
                res=https.getresponse()
                if res.status==200:
                    data=json.loads(res.read(65536))
                    flags=data.get('capabilities',{})
                    if (data.get('serverId')==server_id and flags.get('managedDirect') is True
                            and flags.get('adminPortal') is False and data.get('accounts',{}).get('origin')==ISSUER):
                        return
                    break
            finally:https.close()
        except (OSError,http.client.HTTPException):
            pass
        STOP.wait(.4)
    raise Unavailable('No se pudo validar el certificado o el nodo. Se mantiene la pasarela.')


class DirectService:
    def __init__(self):
        self.current=None
        self.proxy=None
        self.proxy_config=None
        self.router=None
        self.announced=False
        self.next_cert=0

    def stop_proxy(self):
        if self.proxy and self.proxy.poll() is None:
            self.proxy.terminate()
            try:self.proxy.wait(timeout=8)
            except subprocess.TimeoutExpired:
                self.proxy.kill()
                self.proxy.wait()
        self.proxy=None
        self.proxy_config=None

    def set_proxy(self,host,chain,key,local=None):
        cert=(host,chain.resolve(),key.resolve(),local)
        if self.proxy and self.proxy.poll() is None and self.proxy_config==cert:
            return
        conf=STATE.parent/'node-nginx.conf'
        atomic(conf,proxy_config(host,chain,key,local))
        cmd=['/usr/sbin/nginx','-p',str(STATE.parent)+'/', '-c',str(conf)]
        subprocess.run(cmd+['-t'],check=True,capture_output=True,timeout=10)
        self.stop_proxy()
        self.proxy=subprocess.Popen(cmd,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
        self.proxy_config=cert

    def tick(self):
        link=binding()
        if self.current and self.current!=link:self.close()
        self.current=link
        if time.monotonic()<self.next_cert:
            raise Unavailable('Se reintentará la emisión más tarde.')
        initial=exchange(link,'plan')
        validate(link,initial)
        try:
            chain,key=certificate(link)
        except Exception:
            self.next_cert=time.monotonic()+3600
            raise
        if STOP.is_set() or binding()!=link:return
        plan=exchange(link,'prepare')
        origin=validate(link,plan)
        lan=plan.get('lanOrigin')
        local=lan.split('://',1)[1].split(':',1)[0] if lan else None
        self.set_proxy(plan['host'],chain,key,local)
        if lan:atomic(STATE.with_suffix('.lan'),lan+'\n')
        else:STATE.with_suffix('.lan').unlink(missing_ok=True)
        atomic(STATE,origin+'\n')
        verify_self(plan['host'],link.server)
        if local:verify_self(local,link.server)
        if os.environ.get('DUOMUSIC_UPNP')=='true':
            if not self.router:self.router=PortLease(link,PORT)
            self.router.update(plan['ipv4'])
        if STOP.is_set() or binding()!=link:return
        published=exchange(link,'publish',directOrigin=origin,**({'lanOrigin':lan} if lan else {}))
        if validate(link,published)!=origin or published.get('published') is not True:
            raise Unavailable('La dirección directa cambió durante la publicación.')
        if not self.announced:print('Ruta directa verificada.',flush=True)
        self.announced=True

    def close(self):
        STATE.unlink(missing_ok=True)
        STATE.with_suffix('.lan').unlink(missing_ok=True)
        self.stop_proxy()
        if self.router:
            self.router.close()
            self.router=None
        if self.current is not None:
            with contextlib.suppress(Exception):exchange(self.current,'withdraw')
        self.current=None
        self.announced=False

    def serve(self):
        if os.environ.get('DUOMUSIC_DIRECT_ENABLED')!='true':
            raise Unavailable('El conector de este nodo está desactivado.')
        signal.signal(signal.SIGTERM,lambda *_:STOP.set())
        signal.signal(signal.SIGINT,lambda *_:STOP.set())
        last_error=''
        try:
            while not STOP.is_set():
                try:
                    self.tick()
                    last_error=''
                    for _ in range(12):
                        if STOP.wait(5):break
                        if binding()!=self.current or not self.proxy or self.proxy.poll() is not None:
                            self.close()
                            break
                except Exception as e:
                    self.close()
                    error=str(e) if isinstance(e,Unavailable) else type(e).__name__
                    if error!=last_error:print(error,file=sys.stderr,flush=True)
                    last_error=error
                    STOP.wait(45)
        finally:self.close()


def main():
    os.umask(0o077)
    if not 1024<=PORT<=65535 or PORT in (3000,3101):
        raise Unavailable('Usa un puerto TCP distinto de las escuchas privadas.')
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('operation',choices=['serve','challenge','cleanup','plan','withdraw'])
    action=parser.parse_args().operation
    if action=='serve':DirectService().serve()
    elif action in ('challenge','cleanup'):proof(action)
    elif action=='withdraw':exchange(binding(),'withdraw')
    else:
        link=binding()
        print(validate(link,exchange(link,'plan')))


if __name__=='__main__':
    try:main()
    except Exception as e:
        sys.exit(str(e) if isinstance(e,Unavailable) else 'Conector detenido · '+type(e).__name__)
