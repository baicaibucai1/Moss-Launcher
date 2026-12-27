#!/usr/bin/perl
# Test adapter only. Use test-live.sh, never call against an installed service.
use strict;
use warnings;
use IO::Socket::UNIX;
use Socket qw(SOCK_STREAM);
use IPC::Open2;
$|=1;
my $ctl='/run/mossctl';
my $both='monitor.read,logs.read';
my $me=$<;
my $role=shift // 'qa';
my $base="/run/moss-read-$me";
sub check { die "fixture assertion at line ".(caller)[2]."\n" unless $_[0] }
sub pause_short {select undef,undef,undef,0.01}
sub slurp {open my $f,'<',$_[0] or die "fixture open\n"; local $/; return scalar <$f>}
sub field {my ($v,$name)=@_; $v =~ /"\Q$name\E":"([a-z0-9.-]+)"/ or die "missing $name at line ".(caller)[2]."\n"; return $1}
sub expect {my ($v,$pattern)=@_; die "unexpected result at line ".(caller)[2]."\n" unless defined $v && $v =~ $pattern}
sub read_line {my ($s)=@_; my $v=<$s>; die "unexpected EOF at line ".(caller)[2]."\n" unless defined $v; return $v}
sub client {
    check($me==65001 || $me==65002);
    check(!-r '/var/lib/moss-control-auth/state.json');
    check(!-r '/var/lib/survival/logs/latest.log' && !-r '/etc/moss-control/config.json');
    check(!IO::Socket::UNIX->new(Type=>SOCK_STREAM,Peer=>'/run/moss-control.sock'));
    check(!IO::Socket::UNIX->new(Type=>SOCK_STREAM,Peer=>"$base/owner"));
    my $s=IO::Socket::UNIX->new(Type=>SOCK_STREAM,Peer=>"$base/device") or die "device connect\n";
    $s->autoflush(1);
    my ($service,$dev,$fp)=split /\n/,slurp("/run/$me/meta");
    print $s qq({"op":"hello","serviceId":"$service","deviceId":"$dev","instance":"survival","actions":"$both","ttl":180}\n);
    my $hello=read_line($s);
    my $message=pack 'H*',field($hello,'messageHex');
    my @part=split /\n/,$message;
    check(@part==18 && $part[0] eq 'moss-local-read-v1' && $part[1] eq $service && $part[2] eq 'qa' && $part[3] eq $dev && $part[4] eq $fp);
    check($part[9] eq 'survival' && $part[11] eq $both && $part[12] eq '180' && $part[17] =~ /^[0-9a-f]{64}$/);
    open my $file,'>',"/run/$me/msg" or die "device scratch\n";
    print $file $message; close $file;
    open my $p,'-|','openssl','pkeyutl','-sign','-rawin','-inkey',"/run/$me/key",'-in',"/run/$me/msg" or die "sign\n";
    my $sig=unpack 'H*',do {local $/; <$p>}; close $p or die "signing failed\n";
    print $s qq({"op":"proof","signature":"$sig"}\n);
    print read_line($s);
    while (my $line=<STDIN>) {
        print $s $line unless $line eq "next\n";
        my $v=read_line($s);
        check(index($v,$sig)<0 && index($v,'private-')<0);
        print $v;
    }
}
# Require the private PID/mount/network sandbox built by test-live.sh.
check($0 eq '/run/test-live.pl');
my %mount=map {$_=>0} qw(/run /etc /var/lib /tmp);
for (split /\n/,slurp('/proc/self/mountinfo')) {
    $mount{$1}=1 if m{^\d+ \d+ \d+:\d+ / (/run|/etc|/var/lib|/tmp) .* - tmpfs };
}
check(!grep {!$_} values %mount);
if ($role eq 'device') { client();exit 0 }
check($me==0 && $role eq 'qa' && -f '/run/qa/policy');
my @drop=('setpriv','--no-new-privs','--clear-groups');
sub spawn {
    my ($file,@cmd)=@_;
    my $pid=fork();die "fork\n" unless defined $pid;
    if (!$pid) {
        open STDOUT,'>',"qa/$file.out" or die;
        open STDERR,'>>',"qa/$file.audit" or die;
        exec @cmd or die "start\n";
    }
    return $pid;
}
sub wait_path {
    my ($path)=@_;
    for (1..400) {return if -e $path;pause_short()}
    die "timeout $path\n";
}
sub auth {
    my $ok=shift;
    open my $p,'-|',$ctl,'auth',@_,'--json' or die "owner CLI\n";
    my $out=do {local $/; <$p>};
    my $done=close $p;
    die "unexpected CLI status for $_[0] $_[1] at line ".(caller)[2]."\n" if !!$done != !!$ok;
    expect($out, $ok ? qr/"ok":true/ : qr/"ok":false/);
    return $out;
}
# Simulate socket activation only. Accept as root, then exec the real worker under
# a separate non-root uid and the fixture config group. Count all work dispatches.
sub workers {
    my $listen=IO::Socket::UNIX->new(Type=>SOCK_STREAM,Local=>'/run/moss-control.sock',Listen=>2) or die "worker listen\n";
    chown 0,65004,'/run/moss-control.sock' or die;
    chmod 0660,'/run/moss-control.sock' or die;
    open my $ready,'>','qa/ready' or die;close $ready;
    while (my $conn=$listen->accept()) {
        print "dispatch\n";
        if (-e 'qa/hold') {
            open my $mark,'>','qa/reading' or die;close $mark;
            pause_short() while -e 'qa/hold';
        }
        my $pid=fork();die unless defined $pid;
        if (!$pid) {
            open STDIN,'<&',$conn or die;open STDOUT,'>&',$conn or die;
            exec @drop,'--reuid=65003','--regid=1',$ctl,'worker' or die;
        }
        close $conn;waitpid($pid,0);check($?==0);
    }
}
my $baseline=0;
sub count {my $s=slurp('qa/worker.out');return scalar(()=$s =~ /dispatch/g)-$baseline}
my $wpid=fork();die unless defined $wpid;
if (!$wpid) {
    open STDOUT,'>','qa/worker.out' or die;$|=1;
    open STDERR,'>','qa/worker.audit' or die;
    workers();exit 0;
}
wait_path('qa/ready');
my $caps=auth(1,'status');
for my $item ('"remoteLogin":false','"credentialIssuance":false','"enabledByDefault":false','"supported":true','"requiresOwnerApproval":true') {
    check(index($caps,$item)>=0);
}
expect(auth(0,'live','serve','0'),qr/invalid_uid/);
expect(auth(0,'live','serve','65004'),qr/agent_restricted/);
# Simulate only sshd's environment. Exercise the actual forced-command adapter,
# SO_PEERCRED, the normal worker and its P1 allowlist without running SSH.
for my $verb ('permissions','auth live list 65001','auth live approve 65001 req digest monitor.read 10') {
    local $ENV{SSH_ORIGINAL_COMMAND}=$verb;
    open my $p,'-|',@drop,'--reuid=65004','--regid=65004',$ctl,'agent' or die;
    my $reply=read_line($p);
    my $ok=close $p;
    if ($verb eq 'permissions') {check($ok);expect($reply,qr/"actor":"qa-agent"/)}
    else {check(!$ok);expect($reply,qr/command_not_allowed/)}
}
$baseline=count();check($baseline==3);
print "PASS forced-command adapter rejects live administration under the P1 agent uid\n";
my (%pid,%client,%in,%out,%session);
sub start {
    my ($uid,$actions)=@_;
    $pid{$uid}=spawn($uid,$ctl,'auth','live','serve',$uid,'--json');
    wait_path("/run/moss-read-$uid/device");
    for(1..200){last if ((stat("/run/moss-read-$uid"))[2]&0777)==0711; pause_short()}
    expect(auth(1,'live','list',$uid),qr/"data":\[\]/);
    $client{$uid}=open2($out{$uid},$in{$uid},@drop,"--reuid=$uid","--regid=$uid",'perl','/run/test-live.pl','device');
    my $pending=read_line($out{$uid});expect($pending,qr/"stage":"pending"/);
    my $r=field($pending,'requestId');
    expect(auth(1,'live','list',$uid),qr/\Q$r\E/);
    my $show=auth(1,'live','show',$uid,$r);
    my ($svc,$d,$fp)=split /\n/,slurp("qa/$uid");
    check(field($show,'fingerprint') eq $fp && field($show,'deviceId') eq $d);
    check(field($show,'principalId') eq 'qa' && field($show,'instance') eq 'survival');
    expect($show,qr/"actions":"monitor.read,logs.read"/);
    my $digest=field($show,'digest');
    if ($actions eq 'reject') {
        expect(auth(1,'live','reject',$uid,$r),qr/"stage":"rejected"/);
        expect(exchange($uid,'next'),qr/"code":"rejected"/);
        finish($uid,1);
        expect(auth(0,'live','approve',$uid,$r,$digest,$both,60),qr/ipc_unavailable/);
        return;
    }
    if ($actions eq 'self') {
        expect(exchange($uid,qq({"op":"approve","request":"$r"})),qr/invalid_request/);
        finish($uid,0);
        return;
    }
    expect(auth(0,'live','approve',$uid,$r,'bad',$actions,120),qr/review_required/);
    my $approved=auth(1,'live','approve',$uid,$r,$digest,$actions,120);
    my $sid=field($approved,'sessionId');$session{$uid}=$sid;
    expect(exchange($uid,'next'),qr/\Q$sid\E/);
    expect(auth(0,'live','approve',$uid,$r,$digest,$actions,120),qr/invalid_stage/);
    expect(auth(0,'sessions','check',$sid,'monitor.read','survival'),qr/session_not_found/);
    return $d;
}
sub post {my ($uid,$msg)=@_;print {$in{$uid}} "$msg\n"}
sub exchange {my ($uid,$msg)=@_;post($uid,$msg);return read_line($out{$uid})}
sub finish {
    my ($uid,$ok)=@_;
    close $in{$uid};close $out{$uid};waitpid($client{$uid},0);check($?==0);
    waitpid($pid{$uid},0);check($?==($ok ? 0 : 256));check(!-e "/run/moss-read-$uid");
}
sub status {my ($seq,$i)=@_;return qq({"op":"status","seq":$seq,"instance":"$i"})}
my ($a,$b)=(65001,65002);
start($a,'self');start($a,'reject');check(count()==0);
print "PASS device self-approval and rejected request reuse blocked before dispatch\n";
my $first=start($a,$both);
start($b,'monitor.read');
check(count()==0);
print "PASS non-root clients, separate owner review, digest and single-use approval\n";
post($a,status(1,'survival'));post($b,status(1,'survival'));
for my $uid ($a,$b) {
    my $first_read=read_line($out{$uid});
    expect($first_read,qr/"mode":"observe"/);expect($first_read,qr/"reachable":false/);
}
check(count()==2);
print "PASS two concurrent status requests on independent sessions\n";
expect(exchange($a,status(2,'creative')),qr/scope_exceeded/);
expect(exchange($a,'{"op":"logs","seq":3,"instance":"survival","last":51}'),qr/invalid_limit/);
expect(exchange($b,'{"op":"logs","seq":2,"instance":"survival","last":1}'),qr/scope_exceeded/);
check(count()==2);
my $logs=exchange($a,'{"op":"logs","seq":4,"instance":"survival","last":2}');
expect($logs,qr/"events":\[\{"kind":"join","level":"info"\},\{"kind":"tick_lag","level":"warn"\}\]/);
check(count()==3);
print "PASS real low-privilege worker, synthetic status and redacted logs, no out-of-scope dispatch\n";
auth(1,'devices','revoke',$first);
expect(exchange($a,status(5,'survival')),qr/device_revoked/);
finish($a);
check(count()==3);
expect(exchange($b,status(3,'survival')),qr/"mode":"observe"/);
check(count()==4);
print "PASS revoke first device on open stream, second device still works\n";
open my $hold,'>','qa/hold' or die;close $hold;
post($b,status(4,'survival'));wait_path('qa/reading');
auth(1,'live','revoke',$b,$session{$b});
unlink 'qa/hold' or die;
my $denied=read_line($out{$b});expect($denied,qr/session_expired/);
check(index($denied,'observation')<0 && count()==5);
finish($b);
print "PASS owner revocation while worker reply outstanding suppresses result\n";
start($b,'monitor.read');
my $before=count();
auth(1,'live','revoke',$b,$session{$b});
expect(exchange($b,status(1,'survival')),qr/session_expired/);
finish($b);check(count()==$before);
print "PASS idle live session revoked before its next request, no dispatch\n";
start($b,'monitor.read');
auth(1,'principals','disable','qa');
auth(1,'principals','reauthorize','qa','survival',$both,time()+1800);
expect(exchange($b,status(1,'survival')),qr/stale_grant/);
finish($b);check(count()==$before);
print "PASS immediate principal re-grant does not revive the old connection\n";
start($b,'monitor.read');
my $policy=slurp('qa/policy'); $policy =~ s/qa-a.service/qa-new.service/ or die;
open my $cfg,'>','qa/new-policy' or die;print $cfg $policy;close $cfg;
open STDIN,'<','qa/new-policy' or die;
system($ctl,'configure')==0 or die "fixture reconfigure\n";
expect(exchange($b,status(1,'survival')),qr/stale_target/);
finish($b);check(count()==$before);
my $audit=join '',map {slurp($_)} ('qa/65001.audit','qa/65002.audit','qa/worker.audit','/var/lib/moss-control-auth/state.json');
for my $key ('principalId','deviceId','survival','monitor.read','device_revoked','stale_target') {check(index($audit,$key)>=0)}
check($audit !~ /private-survival-canary|messageHex|"signature"|Can't keep up/);
print "PASS replaced mapping blocked, no dispatch, sanitized audit\n";
start($b,'monitor.read');
open my $broken,'>','/var/lib/moss-control-auth/state.json' or die;
print $broken '{';close $broken;
expect(exchange($b,status(1,'survival')),qr/state_invalid/);
finish($b);check(count()==$before);
expect(auth(0,'live','serve',$b),qr/state_invalid/);
check(!-e "/run/moss-read-$b");
print "PASS corrupt isolated identity snapshot fails closed before dispatch\n";
