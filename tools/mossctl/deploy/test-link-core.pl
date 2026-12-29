#!/usr/bin/perl
# Private owner driver and socket activation. Only the wrapper may run this.
use strict;
use warnings;
use IO::Socket::UNIX;
use IO::Socket::INET;
use IO::Select;
use Socket qw(AF_UNIX SOCK_STREAM PF_UNSPEC);
$|=1;
sub check { die "fixture assertion at line ".(caller)[2]."\n" unless $_[0] }
sub slurp { open my $f,'<',$_[0] or die "fixture file\n"; local $/; return scalar <$f> }
sub field { my ($v,$key)=@_; $v =~ /"\Q$key\E":"([a-z0-9-]+)"/ or die "field $key\n"; return $1 }
sub child { my $pid=fork(); die "fork\n" unless defined $pid; return $pid }
sub mark { open my $f,'>',$_[0] or die; close $f or die }
sub pause_short { select undef,undef,undef,0.01 }
sub wait_path { for (1..500) { return if -e $_[0]; pause_short() } die "timeout at line ".(caller)[2]."\n" }
sub redirect {
    open STDERR,'>>',"qa/$_[0].audit" or die;
    open STDOUT,'>>',"qa/$_[0].out" or die; $|=1;
}
my $mode=shift // '';
check($0 eq '/run/test-link-core.pl' && $<==0 && $>==0 && -f 'qa/policy');
my $ssh=$mode eq '--loopback-ssh';
check($ssh || $mode eq '--pipes' || $mode eq '--cleanup-check');
my $mounts=slurp('/proc/self/mountinfo');
for my $dir (qw(/etc /var/lib /var/log /tmp /run /home /root)) {
    check($mounts =~ m{^\d+ \d+ \d+:\d+ / \Q$dir\E .* - tmpfs }m);
}
my @drop=('setpriv','--no-new-privs','--clear-groups');
my $ctl='/run/mossctl';
my $dir='/run/moss-ssh-read-52001';
my ($service,$dev,$fp,$pin,$mapping)=split /\n/,slurp('target');
sub auth {
    open my $p,'-|',$ctl,'auth',@_,'--json' or die "CLI\n";
    my $out=do { local $/; <$p> };
    close $p or die "CLI at line ".(caller)[2]."\n";
    check(index($out,'"ok":true')>=0); return $out;
}
sub owner { my ($verb,@args)=@_; return auth('ssh-read',$verb,52001,@args) }
sub workers {
    redirect('worker');
    my $listener=IO::Socket::UNIX->new(Type=>SOCK_STREAM, Local=>'/run/moss-control.sock', Listen=>3) or die;
    chmod 0600,'moss-control.sock' or die;
    my $select=IO::Select->new($listener);
    mark('qa/ready');
    while (!-e 'qa/done') {
        next unless $select->can_read(0.02);
        my $socket=$listener->accept() or die;
        print "dispatch\n";
        my ($reader,$writer);
        if (-e 'qa/hold') { pipe($reader,$writer) or die }
        my $pid=child();
        if (!$pid) {
            open STDIN,'<&',$socket or die;
            open STDOUT,'>&',($writer // $socket) or die;
            exec @drop,'--reuid=53003','--regid=1',$ctl,'worker' or die;
        }
        if ($writer) {
            # Hold the already completed worker reply until the owner revokes.
            close $writer;
            my $answer=<$reader>; close $reader;
            check(defined($answer) && $answer =~ /"ok":true/ && $answer =~ /"mode":"observe"/);
            mark('qa/reading'); pause_short() while -e 'qa/hold';
            print $socket $answer or die;
        }
        close $socket; check(waitpid($pid,0)==$pid && $?==0);
    }
    close $listener; unlink 'moss-control.sock' or die; exit 0;
}
sub count { my $v=slurp('qa/worker.out'); return scalar(()=$v =~ /dispatch/g) }
sub expect {
    my ($rx,$stage)=@_; my $line=<$rx>;
    die "client ended before $stage\n" unless defined $line && $line eq "$stage\n";
}
# The socketpair connects Rust to a local OpenSSH client in SSH mode.
# Only the fixed command on the other side of sshd can reach the broker.
sub start_sshd {
    my $listener=IO::Socket::INET->new(LocalAddr=>'127.0.0.1',LocalPort=>0,Proto=>'tcp',Listen=>1) or die;
    my $port=$listener->sockport;
    my $pid=child();
    if (!$pid) {
        alarm 10; my $sock=$listener->accept() or die; alarm 0; close $listener;
        open STDIN,'<&',$sock or die; open STDOUT,'>&',$sock or die;
        open STDERR,'>',"qa/sshd-$$.log" or die;
        exec '/usr/sbin/sshd','-i','-e','-o','LogLevel=VERBOSE','-f','/run/qa/config' or die;
    }
    close $listener; return ($pid,$port);
}
sub finish_sshd {
    my ($pid)=@_;
    check(waitpid($pid,0)==$pid);
    my $status=$?;
    my $log="qa/sshd-$pid.log";
    check($status==0 || ($status==255*256 &&
        slurp($log) =~ /Received disconnect [^\r\n]*:11: disconnected by user\s*$/mi));
    unlink $log or die;
}
my $activation=child(); workers() unless $activation;
wait_path('qa/ready');
my %seen;
for my $case (qw(reject monitor inflight both)) {
    my $before=count();
    my $broker=child();
    if (!$broker) { redirect('broker'); exec $ctl,'auth','ssh-read','serve',52001,$pin,'--json' or die }
    wait_path("$dir/device");
    for (1..300) { last if ((stat($dir))[2]&0777)==0711; pause_short() }
    check(((stat($dir))[2]&0777)==0711 && (stat("$dir/device"))[4]==52001 && (stat("$dir/owner"))[4]==0);
    my ($sshd,$port)=start_sshd() if $ssh;
    socketpair(my $client,my $server,AF_UNIX,SOCK_STREAM,PF_UNSPEC) or die;
    my $relay=child();
    if (!$relay) {
        redirect('relay'); close $client;
        open STDIN,'<&',$server or die; open STDOUT,'>&',$server or die;
        if ($ssh) {
            my @options=qw(BatchMode=yes StrictHostKeyChecking=yes HostKeyAlias=moss-fixture
                HostKeyAlgorithms=ssh-ed25519 GlobalKnownHostsFile=none UpdateHostKeys=no
                UserKnownHostsFile=/run/host.known VerifyHostKeyDNS=no IdentitiesOnly=yes
                IdentityAgent=none ForwardAgent=no ClearAllForwardings=yes ControlMaster=no
                ConnectTimeout=8 LogLevel=QUIET);
            exec @drop,'--reuid=51001','--regid=51001','/usr/bin/ssh','-T','-F','none',
                (map {('-o',$_)} @options),'-i','/run/client-1/login','-p',$port,
                '-l','moss-read-1','127.0.0.1' or die;
        }
        exec @drop,'--reuid=52001','--regid=52000',$ctl,'device-ssh' or die;
    }
    close $server;
    pipe(my $rx,my $tx) or die;
    my $rust=child();
    if (!$rust) {
        close $rx; open STDIN,'<&',$client or die; open STDOUT,'>&',$tx or die;
        exec @drop,'--reuid=51001','--regid=51001','/run/link_fixture',$case or die;
    }
    close $tx; close $client;
    expect($rx,'PENDING'); check(count()==$before);
    my $req=field(owner('list'),'requestId'); check(!$seen{$req}++);
    my $proposal=owner('show',$req);
    for my $word ($service,$dev,$fp,$pin,$mapping,$req,'"principalId":"qa"','"entry":"sshReadOnly"',
                  '"instance":"survival"','"actions":"monitor.read,logs.read"','"maxSeconds":180') {
        check(index($proposal,$word)>=0);
    }
    exit 73 if $mode eq '--cleanup-check';
    if ($case eq 'reject') {
        check(index(owner('reject',$req),'"stage":"rejected"')>=0);
    } else {
        mark('qa/hold') if $case eq 'inflight';
        my $scope=$case eq 'both' ? 'monitor.read,logs.read' : 'monitor.read';
        my $sid=field(owner('approve',$req,field($proposal,'digest'),$scope,90),'sessionId');
        check(!$seen{$sid}++);
        if ($case eq 'inflight') {
            wait_path('qa/reading');
            check(index(owner('revoke',$sid),'"stage":"revoked"')>=0);
            unlink 'qa/hold' or die;
        } elsif ($case eq 'both') {
            expect($rx,'OBSERVED'); check(count()==$before+2);
            auth('devices','revoke',$dev); mark('revoked');
        }
    }
    expect($rx,'CLOSED'); check(!defined <$rx>); close $rx;
    check(waitpid($rust,0)==$rust && $?==0);
    for my $pid ($relay,$broker) {
        check(waitpid($pid,0)==$pid && ($?==0 || ($case ne 'monitor' && $?==256)));
    }
    finish_sshd($sshd) if $ssh;
    my $delta=count()-$before;
    check(!-e $dir && $delta==($case eq 'reject' ? 0 : $case eq 'both' ? 2 : 1));
    print "PASS $case, $delta worker dispatch(es), client closed and broker sockets removed\n";
}
mark('qa/done'); check(waitpid($activation,0)==$activation && $?==0);
check(count()==4 && !-e 'moss-control.sock' && !-e $dir);
my $audit=join '',map {slurp($_)} (glob('qa/*.audit'),'/var/lib/moss-control-auth/state.json');
for my $term ('ssh.device','sshReadOnly','device_revoked','session_expired') { check(index($audit,$term)>=0) }
check($audit !~ /messageHex|"signature"|PRIVATE KEY|private-canary|Can't keep up/);
print "PASS no raw proofs or log canaries in audit, children reaped and IPC removed\n";
