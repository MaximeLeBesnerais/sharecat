"""Offline process tests. No Bluetooth, network changes or real transfers."""
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
PHONE = 'AA:BB:CC:DD:EE:FF'


class TestBridge(unittest.TestCase):
    def setUp(self):
        self.work = tempfile.TemporaryDirectory(dir=ROOT)
        self.addCleanup(self.work.cleanup)
        self.dir = Path(self.work.name)
        self.env = dict(os.environ, PATH=str(self.dir)+':/usr/bin:/bin',
                        XDG_CONFIG_HOME=str(self.dir), XDG_STATE_HOME=str(self.dir/'state'), LOG=str(self.dir/'calls'))
        self.cli = self.dir/'sharectl'
        shutil.copy(ROOT/'sharectl', self.cli)
        self.helper('bluetoothctl', 'echo "Device AA:BB:CC:DD:EE:FF Example"')
        self.helper('mullvad', 'if [ "$1" = status ]; then echo Connected; else echo "$*" >>"$LOG"; fi')
        self.helper('nmcli', """case "$*" in
*DEVICE,TYPE,STATE*) echo 'wg0-mullvad:wireguard:connected (externally)';;
*UUID,TYPE,DEVICE*) echo '11111111-1111-1111-1111-111111111111:vpn:tun0'
echo '22222222-2222-2222-2222-222222222222:wireguard:wg0-mullvad';;
*) echo "$*" >>"$LOG";;
esac""")
        self.backend = 'target/release/sharecat-headless'
        self.helper(self.backend, """echo "$*" >>"$LOG"
echo '{"event":"offer"}'
read -r decision
[ "$decision" = '{"accept":true}' ] || exit 1
echo '{"event":"finished","ok":true}'""")
        # Provide a deterministic wireless adapter even in CI.
        self.cli.write_text(self.cli.read_text().replace('def wifi():', "def wifi():\n    return ['wifi0']"))

    def helper(self, name, body):
        p = self.dir/name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text('#!/bin/sh\n'+body+'\n')
        p.chmod(0o700)

    def call(self, *args, ok=True):
        p = sp.run([self.cli,*args],env=self.env,text=True,timeout=8,
                   input='{"accept":true}\n',capture_output=True)
        result = [json.loads(line) for line in p.stdout.splitlines()]
        self.assertEqual(result[-1],dict(event='finished',api=1,ok=ok),p.stderr+str(result))
        self.assertEqual(p.returncode==0,ok)
        self.assertEqual(sum(e['event']=='finished' for e in result),1)
        return result

    def test_receive_diagnostics(self):
        self.helper(self.backend, """echo "MTA scan response installed" >&2
echo "STATUS characteristic read: SECRET" >&2
echo '{"event":"status","message":"连接到 WiFi: SECRET"}'
echo '{"event":"finished","ok":true}'""")
        self.call('receive','--vpn','keep')
        data = (self.dir/'state/mta-share/events.jsonl').read_text()
        for stage in ('MTA scan response installed','STATUS characteristic read','joining_phone_wifi'):
            self.assertIn(stage,data)
        self.assertNotIn('SECRET',data)

    def test_persistent_private_log(self):
        self.helper(self.backend, """echo "direct ATT attempt 1: Device or resource busy (os error 16) SECRET" >&2
echo '{"event":"status","message":"热点已创建: SECRET"}'
echo '{"event":"error","message":"SECRET"}'
exit 1""")
        self.call('receive','--vpn','keep',ok=False)
        log = self.dir/'state/mta-share/events.jsonl'
        data = log.read_text()
        self.assertIn('Device or resource busy',data)
        self.assertIn('os error 16',data)
        self.assertIn('wifi_ready',data)
        self.assertNotIn('SECRET',data)
        self.assertEqual(log.stat().st_mode & 0o777,0o600)
        self.assertFalse(json.loads(data.splitlines()[-1])['ok'])
        log.write_text('x'*(512*1024))
        self.call('settings')
        self.assertTrue(log.with_suffix('.jsonl.1').exists())
        self.assertLess(log.stat().st_size,1000)

    def test_send_selection(self):
        self.helper('target/release/sharecat-send-cli', """echo "$*" >>"$LOG"
echo '{"event":"finished","ok":true}'""")
        self.call('send','--vpn','keep','--address',PHONE,'--brand','Xiaomi',str(self.cli))
        self.call('send','--vpn','keep','--address',PHONE,'--brand','Oppo',str(self.cli))
        first,second=(self.dir/'calls').read_text().splitlines()
        self.assertIn('--xiaomi',first)
        self.assertNotIn('--xiaomi',second)
        self.assertIn(PHONE,second)
        self.call('send','--address','auto',str(self.cli),ok=False)

    def test_preferences(self):
        self.assertTrue(self.call('settings')[0]['out'].endswith('/Downloads/ShareCat'))
        out = self.dir / 'Incoming files'
        self.call('settings','--name','My PC','--out',str(out))
        self.call('remember',PHONE)
        self.call('forget')
        self.call('receive','--vpn','keep')
        self.call('receive','--vpn','keep','--name','Once','--out',str(self.dir))
        first,second=(self.dir/'calls').read_text().splitlines()
        self.assertIn('--name My PC --out '+str(out),first)
        self.assertIn('--name Once --out '+str(self.dir),second)
        self.assertEqual(self.call('settings')[0]['name'],'My PC')
        self.call('settings','--name','  ',ok=False)
        self.call('settings','--out',str(self.cli),ok=False)

    def test_enroll(self):
        self.helper(self.backend, """echo "$*" >>"$LOG"
echo '{"event":"offer","automatic":false,"enroll":true,"bond":"AA:BB:CC:DD:EE:FF"}'
read -r decision
[ "$decision" = '{"accept":true}' ] || exit 1
echo '{"event":"complete","files":["example.txt"]}'
echo '{"event":"finished","ok":true}'""")
        result = self.call('receive','--vpn','keep','--enroll')
        self.assertEqual(result[-2]['owner'],PHONE)
        self.assertEqual(self.call('settings')[0]['mode'],'owner')
        self.assertIn('--enroll',(self.dir/'calls').read_text())
        self.helper(self.backend, """echo '{"event":"offer","automatic":false,"enroll":true,"bond":"00:11:22:33:44:55"}'
echo '{"event":"finished","ok":false}'
exit 1""")
        self.call('receive','--vpn','keep','--enroll',ok=False)
        self.assertEqual(self.call('settings')[0]['owner'],PHONE)
        self.assertEqual(self.call('settings')[0]['mode'],'owner')

    def test_no_enrollment_from_unverified_or_empty_offer(self):
        self.call('receive','--vpn','keep','--enroll',ok=False)
        self.helper(self.backend, """echo '{"event":"offer","automatic":false,"enroll":true,"bond":"AA:BB:CC:DD:EE:FF"}'
echo '{"event":"complete","files":[]}'
echo '{"event":"finished","ok":true}'""")
        self.call('receive','--vpn','keep','--enroll',ok=False)
        self.assertIsNone(self.call('settings')[0]['owner'])

    def test_owner(self):
        self.call('mode','owner',ok=False)
        self.call('remember','00:11:22:33:44:55',ok=False)
        self.call('remember',PHONE)
        self.assertEqual((self.dir/'mta-share/config.json').stat().st_mode & 0o777,0o600)
        self.call('mode','owner')
        self.call('receive','--vpn','keep')
        self.assertIn('--owner '+PHONE,(self.dir/'calls').read_text())
        self.helper('bluetoothctl','exit 0')
        self.call('receive',ok=False)
        self.assertIsNone(self.call('forget')[0]['owner'])

    def test_manual_vpn_gate(self):
        self.helper('target/release/sharecat-send-cli','exit 1')
        for args in [('receive',),('receive','--enroll'),('send','--address',PHONE,str(self.cli))]:
            self.assertEqual(self.call(*args,ok=False)[0]['event'],'vpn_blocked')
        self.assertFalse((self.dir/'calls').exists())
        self.helper('mullvad','echo Disconnected')
        self.helper('nmcli','case "$*" in *DEVICE,TYPE,STATE*) echo "tun0:tun:connected (externally)";; esac')
        self.assertEqual(self.call('receive',ok=False)[0]['unmanaged'],['tun0'])
        self.helper('nmcli','exit 0')
        self.call('receive')
        self.assertEqual(len((self.dir/'calls').read_text().splitlines()),1)

    def test_connected_mullvad_does_not_reconnect(self):
        self.call('settings')
        journal = self.dir/'mta-share/restore.json'
        journal.write_text('["mullvad"]')
        self.call('recover')
        self.assertEqual(json.loads(journal.read_text()), [])
        self.assertFalse((self.dir/'calls').exists())

    def test_reverse_restore(self):
        events = self.call('receive','--vpn','auto')
        self.assertEqual(events[-2]['event'],'vpn_restored')
        calls=(self.dir/'calls').read_text().splitlines()
        self.assertEqual(len(calls),5)
        self.assertEqual(calls[0],'disconnect --wait')
        self.assertIn('down uuid 1111',calls[1])
        self.assertNotIn('--owner',calls[2])
        self.assertIn('up uuid 1111',calls[3])
        self.assertEqual(calls[-1],'connect --wait')

    def test_failed_restore(self):
        self.helper('mullvad','case "$1" in status) echo Connected;; connect) exit 1;; esac')
        self.call('receive','--vpn','auto',ok=False)
        self.assertTrue(self.call('status')[0]['recovery_pending'])
        self.helper('mullvad','echo Disconnected')
        self.call('recover')
        self.assertFalse(self.call('status')[0]['recovery_pending'])

    def test_cancel(self):
        self.helper(self.backend, """trap 'exit 1' TERM
echo '{"event":"status"}'
while true; do sleep 0.05; done""")
        with sp.Popen([self.cli,'receive','--vpn','auto'],env=self.env,stdout=sp.PIPE,text=True) as p:
            for line in p.stdout:
                if json.loads(line)['event']=='status':
                    p.terminate()
                    break
            output,_=p.communicate(timeout=5)
            self.assertIn('vpn_restored',output)
            self.assertNotEqual(p.returncode,0)

    def test_custom_and_errors(self):
        self.helper('mta-share/vpn.d/example','if [ "$1" = status ]; then echo connected; else echo "$*" >>"$LOG"; fi')
        self.helper(self.backend,'exit 1')
        self.call('receive','--vpn','auto',ok=False)
        self.assertEqual([v for v in (self.dir/'calls').read_text().splitlines() if v in ('down','up')], ['down','up'])
        self.call('send',ok=False)


if __name__=='__main__':
    unittest.main()
