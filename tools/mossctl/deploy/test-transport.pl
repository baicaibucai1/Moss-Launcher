#!/usr/bin/perl
# Test-only local owner and socket activation harness. Never run outside the wrapper.
use strict;
use warnings;
use IO::Socket::UNIX;
use IO::Socket::INET;
use Socket qw(AF_UNIX SOCK_STREAM PF_UNSPEC);
use POSIX qw(dup2);
$|=1;
my $mode=shift // '';
my $ctl='/run/mossctl';
my $both='monitor.read,logs.read';
my $mon='monitor.read';
sub check { die "fixture assertion at line ".(caller)[2]."\n" unless $_[0] }
sub slurp {open my $f,'<',$_[0] or die "fixture file\n";local $/;return scalar <$f>}
sub field {my ($v,$key)=@_;$v =~ /"\Q$key\E":"([a-z0-9.-]+)"/ or die "field $key at line ".(caller)[2]."\n";return $1}
sub expect {my ($v,$word)=@_;die "missing $word at line ".(caller)[2]."\n" unless defined($v) && index($v,$word)>=0}
sub touch {open my $f,'>',$_[0] or die;close $f or die}
sub pause_short {select undef,undef,undef,0.01}
sub wait_path {for (1..500){return if -e $_[0];pause_short()}die "fixture timeout at line ".(caller)[2]."\n"}
sub child {my $p=fork();die "fork\n" unless defined $p;return $p}
sub redirect {open STDERR,'>>',"qa/$_[0].audit" or die;open STDOUT,'>',"qa/$_[0].out" or die;$|=1}
check($0 eq '/run/test-transport.pl' && $<==0 && $>==0 && -f 'qa/policy');
check($mode =~ /\A--(?:pipes|loopback-ssh|cleanup-check)\z/);
my $mounts=slurp('/proc/self/mountinfo');
for my $dir (qw(/etc /var/lib /var/log /tmp /run /home /root)) {
    check($mounts =~ m{^\d+ \d+ \d+:\d+ / \Q$dir\E .* - tmpfs }m);
}
my @drop=('setpriv','--no-new-privs','--clear-groups');
my $ssh=$mode eq '--loopback-ssh';
sub run {
    my ($ok,@cmd)=@_;
    open my $p,'-|',@cmd or die "CLI\n";
    my $out=do {local $/;<$p>};my $done=close $p;
    die "CLI result at line ".(caller)[2]."\n" if !!$done != !!$ok;
    expect($out,$ok ? '"ok":true' : '"ok":false');return $out;
}
sub auth {my ($ok,@cmd)=@_;return run($ok,$ctl,'auth',@cmd,'--json')}
# Count every accepted connection, including denied P1 commands. No privilege
# substitution: the child gets the accepted socket and executes the real worker.
sub workers {
    redirect('worker');
    my $listener=IO::Socket::UNIX->new(Type=>SOCK_STREAM,Local=>'/run/moss-control.sock',Listen=>3) or die;
    chown 0,53004,'moss-control.sock' or die;chmod 0660,'moss-control.sock' or die;
    touch('qa/ready');
    while(my $c=$listener->accept()) {
        print "dispatch\n";
        my ($reader,$writer);
        if (-e 'qa/hold') {pipe($reader,$writer) or die;}
        my $pid=child();
        if (!$pid) {
            open STDIN,'<&',$c or die;
            open STDOUT,'>&',($writer // $c) or die;
            exec @drop,'--reuid=53003','--regid=1',$ctl,'worker' or die;
        }
        if ($writer) {
            # Delay only delivery. The worker must already have authenticated
            # the real root peer and produced a successful observation.
            close $writer;
            my $answer=<$reader>;close $reader;
            expect($answer,'"ok":true');expect($answer,'"mode":"observe"');
            touch('qa/reading');pause_short() while -e 'qa/hold';
            print $c $answer or die;
        }
        close $c;waitpid($pid,0);check($?==0);
    }
    die "activation\n";
}
my $baseline=0;
sub count {my $v=slurp('qa/worker.out');return scalar(()=$v =~ /dispatch/g)-$baseline}
workers() unless child();wait_path('qa/ready');
my ($service,$dev,$fp,$pin)=split /\n/,slurp('trust-1');
my $entry='ssh-read';
expect(auth(1,'status'),'"sshReadOnly"');
expect(auth(0,$entry,'serve',53004,$pin),'agent_restricted');
expect(auth(0,$entry,'serve',0,$pin),'invalid_uid');
expect(auth(0,$entry,'serve',65534,$pin),'invalid_uid');
expect(auth(0,$entry,'serve',52001),'invalid_arguments');
expect(run(0,$ctl,'device-ssh'),'access_denied');
my @login=(@drop,'--reuid=52001','--regid=52000',$ctl);
expect(run(0,@login,'device-ssh',52002),'access_denied');
expect(run(0,@login,'device-ssh'),'ipc_unavailable');
expect(run(0,@login,'auth',$entry,'list',52001,'--json'),'access_denied');
{
    local $ENV{SSH_TTY}='/dev/pts/test';
    expect(run(0,@login,'device-ssh'),'access_denied');
}
for my $verb ('permissions','auth ssh-read list 52001','device-ssh','auth ssh-read approve 52001 req d monitor.read 5') {
    local $ENV{SSH_ORIGINAL_COMMAND}=$verb;
    my $ok=$verb eq 'permissions';
    expect(run($ok,@drop,'--reuid=53004','--regid=53004',$ctl,'agent'),$ok ? '"actor":"qa-agent"' : 'command_not_allowed');
}
expect(run(1,$ctl,'instance','list','--json'),'survival');
$baseline=count();check($baseline==5);
print "PASS default off, root/reserved/extra UID, P1 agent routing and local CLI (simulated P1 environment)\n";
my %streams;
sub owner {
    my ($k,$ok,$op,@args)=@_;my $x=$streams{$k};
    return auth($ok,$x->{entry},$op,$x->{uid},@args);
}
sub serve {
    my ($k,$wrong)=@_;my $local=($k eq 'local');my $i=$local ? 1 : $k;
    my $uid=($local ? 51000 : 52000)+$i;
    my $dir=$local ? "/run/moss-read-$uid" : "/run/moss-ssh-read-$uid";
    my $e=$local ? 'live' : $entry;
    my @args=($e,'serve',$uid);
    push @args,($wrong ? 'fe'x32 : $pin) unless $local;
    my $pid=child();
    if (!$pid) {redirect("broker-$k");exec $ctl,'auth',@args,'--json' or die;}
    $streams{$k}={i=>$i,dir=>$dir,uid=>$uid,entry=>$e,pid=>$pid};
    wait_path("$dir/device");
    for (1..300) {last if ((stat($dir))[2]&0777)==0711;pause_short()}
    check(((stat($dir))[2]&0777)==0711 && (stat("$dir/device"))[4]==$uid && (stat("$dir/owner"))[4]==0);
    expect(owner($k,1,'list'),'"data":[]');
}
# Private loopback + one inetd-mode sshd per connection, or a socketpair
# replacing ONLY the SSH byte stream. The broker always verifies SO_PEERCRED.
sub connect_device {
    my ($k,$case)=@_;my $x=$streams{$k};my $i=$x->{i};
    my $local=$k eq 'local';my $transport=$local ? 'local' : ($ssh ? '--loopback-ssh' : '--pipes');
    my ($device,$server,$listener);my $port=0;
    if (!$local) {
        if ($ssh) {
            $listener=IO::Socket::INET->new(LocalAddr=>'127.0.0.1',LocalPort=>0,Proto=>'tcp',Listen=>1) or die;
            $port=$listener->sockport();
        } else { socketpair($device,$server,AF_UNIX,SOCK_STREAM,PF_UNSPEC) or die; }
        $x->{server}=child();
        if (!$x->{server}) {
            redirect('transport');
            if ($ssh) {alarm 10;$server=$listener->accept() or die;alarm 0;close $listener;}
            open STDIN,'<&',$server or die;open STDOUT,'>&',$server or die;
            if ($ssh) {
                # Private tmpfs, one log per connection. Never print sshd output.
                open STDERR,'>',"qa/sshd-$$.log" or die;
                exec '/usr/sbin/sshd','-i','-e','-o','LogLevel=VERBOSE','-f','/run/qa/config' or die;
            }
            $ENV{SSH_ORIGINAL_COMMAND}='command-canary' if $case eq 'command';
            exec @drop,"--reuid=$x->{uid}",'--regid=52000',$ctl,'device-ssh' or die;
        }
        if ($ssh) {close $listener;} else {close $server;}
    }
    pipe(my $rx,my $write) or die;pipe(my $read,my $tx) or die;
    $x->{client}=child();
    if (!$x->{client}) {
        open STDIN,'<&',$read or die;open STDOUT,'>&',$write or die;
        if ($device) {
            # Preserve only this channel across exec, even if socketpair chose fd 3.
            open my $copy,'+<&',$device or die;
            dup2(fileno($copy),3)==3 or die;
        }
        my $uid=51000+$i;
        exec @drop,"--reuid=$uid","--regid=$uid",'perl','/run/read-device.pl',$transport,$port,$case or die;
    }
    close $device if $device;close $read;close $write;
    $tx->autoflush(1);$x->{in}=$tx;$x->{out}=$rx;
}
sub post {my ($k,$line)=@_;print {$streams{$k}{in}} "$line\n" or die "control\n"}
sub read_reply {
    my ($k)=@_;my $f=$streams{$k}{out};my $line=<$f>;
    die "device ended at line ".(caller)[2]."\n" unless defined $line;
    check($line !~ /messageHex|signature|private-canary|command-canary/);return $line;
}
sub exchange {my ($k,$line)=@_;post($k,$line);return read_reply($k)}
sub disconnect {
    my ($k,$send)=@_;my $x=$streams{$k};
    post($k,'close') if $send;
    close $x->{in};close $x->{out};
    waitpid($x->{client},0);check($?==0);
    if (my $pid=$x->{server}) {
        my $reaped=waitpid($pid,0);my $status=$?;
        check($reaped==$pid);
        if ($send && $x->{sid}) {
            # The device already required ssh's remote command status to be zero.
            # Some sshd -i versions exit 255 on SSH_DISCONNECT_BY_APPLICATION.
            # Require evidence for this connection, not just the daemon exit code.
            check($status==0 || ($ssh && $status==255*256 &&
                slurp("qa/sshd-$pid.log") =~ /Received disconnect [^\r\n]*:11: disconnected by user\s*$/mi));
        }
        unlink "qa/sshd-$pid.log" or die "fixture cleanup\n" if $ssh;
    }
}
sub finish {
    my ($k,$send)=@_;my $x=$streams{$k};disconnect($k,$send);
    waitpid($x->{pid},0);
    if ($send) {check($?==0)} else {check($?==0 || $?==256)}
    check(!-e $x->{dir});delete $streams{$k};
}
sub pending {
    my ($k,$case)=@_;my $x=$streams{$k};connect_device($k,$case // 'normal');
    my $p=read_reply($k);expect($p,'"stage":"pending"');my $r=field($p,'requestId');
    expect(owner($k,1,'list'),$r);
    my $show=owner($k,1,'show',$r);
    my ($s,$d,$f,$h)=split /\n/,slurp("trust-$x->{i}");
    for my $term ($s,$d,$f,$r,'"principalId":"qa"','"instance":"survival"','"actions":"monitor.read,logs.read"','"maxSeconds":180') {expect($show,$term)}
    if ($k eq 'local') {expect($show,'"entry":"readOnly"');check(index($show,'hostKeySha256')<0)}
    else {expect($show,'"entry":"sshReadOnly"');check(field($show,'hostKeySha256') eq $h)}
    $x->{req}=$r;$x->{digest}=field($show,'digest');
}
sub approve {
    my ($k,$actions)=@_;my $x=$streams{$k};
    my $reply=owner($k,1,'approve',$x->{req},$x->{digest},$actions,90);
    my $sid=field($reply,'sessionId');my $active=exchange($k,'active');
    expect($active,$sid);expect($active,qq("actions":"$actions"));
    expect(owner($k,1,'list'),$sid);$x->{sid}=$sid;
    expect(auth(0,'sessions','check',$sid,$mon,'survival'),'session_not_found');
    return $sid;
}
serve(1);
expect(run(0,@drop,'--reuid=53004','--regid=53004',$ctl,'device-ssh'),'ipc_unavailable');
expect(run(0,@drop,'--reuid=52002','--regid=52000',$ctl,'device-ssh'),'ipc_unavailable');
check(-S "$streams{1}{dir}/device");
if ($mode eq '--cleanup-check') {pending(1);exit 73;}
if ($ssh) {
    connect_device(1,'bad-host');expect(read_reply(1),'host-refused');disconnect(1);
    check(-S "$streams{1}{dir}/device");print "PASS OpenSSH wrong known_hosts key rejected before forced command\n";
}
connect_device(1,'command');expect(read_reply(1),'access_denied');disconnect(1);
check(-S "$streams{1}{dir}/device");
expect(auth(0,$entry,'serve',52001,$pin),'runtime_busy');
pending(1,'verify');
my ($req,$digest)=@{$streams{1}}{qw(req digest)};
finish(1,1);
expect(auth(0,$entry,'approve',52001,$req,$digest,$mon,30),'ipc_unavailable');
check(count()==0);print "PASS remote command refused, 19 signed fields checked, disconnect during review invalidates request\n";
for my $case (qw(wrong-pin service device external-uid no-proof oversize timeout)) {
    my %code=('wrong-pin'=>'refused-before-sign',service=>'service_mismatch',device=>'device_not_found',
        'external-uid'=>'invalid_request','no-proof'=>'invalid_stage',oversize=>'frame_too_large',timeout=>'deadline_expired');
    serve(1,$case eq 'wrong-pin');connect_device(1,$case);expect(read_reply(1),$code{$case});finish(1);check(count()==0);
}
print "PASS host binding, service, device, UID, premature read, oversized and stalled frames, zero dispatch\n";
for my $case (qw(early self reject)) {
    serve(1);pending(1);
    if ($case eq 'reject') {expect(owner(1,1,'reject',$streams{1}{req}),'rejected')}
    expect(exchange(1,$case),$case eq 'reject' ? 'rejected' : 'invalid_sequence');finish(1);check(count()==0);
}
print "PASS no unapproved reads or self-approval, explicit rejection, zero dispatch\n";
for my $pair ([1,1],[1,'local'],['local',1]) {
    my ($a,$b)=@$pair;
    serve($a);pending($a,'save');finish($a,1);
    serve($b);connect_device($b,'replay');expect(read_reply($b),'invalid_proof');finish($b);check(count()==0);
}
print "PASS proof replay on reconnect and both local/SSH directions denied\n";
serve('local');pending('local');serve(1);pending(1);
for my $k ('local',1) {
    my $other=$k eq 'local' ? 1 : 'local';
    expect(owner($k,0,'approve',$streams{$k}{req},$streams{$other}{digest},$mon,30),'review_required');
}
my $local=approve('local',$mon);my $old=approve(1,$mon);
expect(owner(1,0,'revoke',$local),'invalid_stage');expect(owner('local',0,'revoke',$old),'invalid_stage');
finish('local',1);finish(1,1);
serve(1);connect_device(1,'old-session');post(1,$old);expect(read_reply(1),'invalid_request');finish(1);check(count()==0);
print "PASS disjoint approvals and session IDs, no session resume\n";
serve(1);pending(1);my $sid=approve(1,$both);check($sid ne $old);
serve(2);pending(2);my $sid2=approve(2,$mon);
expect(exchange(2,'logs 1 survival'),'scope_exceeded');expect(exchange(1,'status 1 creative'),'scope_exceeded');check(count()==0);
post(1,'status 2 survival');post(2,'status 2 survival');
for my $k (1,2) {expect(read_reply($k),'"mode":"observe"')}
check(count()==2);
my $events=exchange(1,'logs 3 survival');expect($events,'"mode":"events-only"');
expect($events,'"events":[{"kind":"join","level":"info"},{"kind":"tick_lag","level":"warn"}]');check(count()==3);
print "PASS separate approvals, scoped reads, concurrent status, real worker and synthetic redacted events\n";
auth(1,'devices','revoke',$dev);expect(exchange(1,'status 4 survival'),'device_revoked');finish(1);check(count()==3);
expect(exchange(2,'status 3 survival'),'"mode":"observe"');check(count()==4);
print "PASS revoking one device leaves the other session usable\n";
touch('qa/hold');post(2,'status 4 survival');wait_path('qa/reading');
expect(owner(2,1,'revoke',$sid2),'revoked');unlink 'qa/hold' or die;
my $answer=read_reply(2);expect($answer,'session_expired');check(index($answer,'observation')<0 && count()==5);finish(2);
print "PASS revocation suppresses an already completed real worker result\n";
serve(2);pending(2);approve(2,$mon);
expect(exchange(2,'status 1 survival'),'"mode":"observe"');expect(exchange(2,'status 1 survival'),'invalid_sequence');finish(2);check(count()==6);
my $audit=join '',map {slurp($_)} (glob('qa/*.audit'),'/var/lib/moss-control-auth/state.json');
for my $term ('ssh.device','sshReadOnly','ssh.readOnly','device_revoked','session_expired',$pin) {expect($audit,$term)}
check($audit !~ /messageHex|"signature"|PRIVATE KEY|private-canary|command-canary|Can't keep up/);
check(!glob('/run/moss-*-read-*') && !glob('/run/moss-read-*'));
print "PASS duplicate sequence blocked, audit sanitized, all broker endpoints gone\n";
