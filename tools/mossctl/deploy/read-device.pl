#!/usr/bin/perl
# Headless fixture device. Use only via test-transport.sh. The control pipes are
# local to the test driver. Neither the private key nor a proof is printed there.
use strict;
use warnings;
use IPC::Open2;
use IO::Socket::UNIX;
use Socket qw(SOCK_STREAM SO_PEERCRED SOL_SOCKET);
use File::Temp qw(tempfile);
$|=1;
sub check {die "device check at line ".(caller)[2]."\n" unless $_[0]}
sub file {
    open my $f,'<',$_[0] or die "device file\n";
    local $/; return scalar <$f>;
}
sub capture {
    open my $f,'-|',@_ or die "device command\n";
    local $/; my $v=<$f>; close $f or die "device command failed\n"; return $v;
}
my $i=$< - 51000;
check(($i==1 || $i==2) && $<==$> && $0 eq '/run/read-device.pl');
my $home="/run/client-$i";
my $mounts=file('/proc/self/mountinfo');
for my $dir (qw(/run /etc /var/lib /tmp)) {
    check($mounts =~ m{^\d+ \d+ \d+:\d+ / \Q$dir\E .* - tmpfs }m);
}
check(-d $home && !-r '/var/lib/moss-control-auth/state.json');
sub sign_bytes {
    my ($f,$path)=tempfile(DIR=>$home,UNLINK=>1);
    print $f $_[0];close $f or die "device scratch\n";
    my $sig=capture('openssl','pkeyutl','-sign','-rawin','-inkey',"$home/key",'-in',$path);
    check(length($sig)==64);return unpack 'H*',$sig;
}
my ($mode,$port,$case)=@ARGV;
if ($mode eq 'pair') {
    my $line=<STDIN>;
    $line =~ /\A\{"serviceId":"(svc-[0-9a-f]{32})","inviteId":"(inv-[0-9a-f]{32})","secret":"([0-9a-f]{64})"\}\n\z/ or die "invalid envelope\n";
    my ($s,$iv,$secret)=($1,$2,$3);
    check(!-e "$home/key");
    system('openssl','genpkey','-algorithm','ED25519','-out',"$home/key")==0 or die "create device\n";
    my $key=substr(capture('openssl','pkey','-in',"$home/key",'-pubout','-outform','DER'),-32);
    open my $pub,'>',"$home/public" or die; print $pub $key;close $pub or die;
    my $pk=unpack 'H*',$key;
    my $sig=sign_bytes(join "\n",'moss-pair-v1',$s,$iv,$secret,$pk);
    print qq({"serviceId":"$s","inviteId":"$iv","secret":"$secret","publicKey":"$pk","signature":"$sig"}\n);
    exit 0;
}
my ($svc,$dev,$fp,$pin)=split /\n/,file("/run/trust-$i");
check($svc =~ /\Asvc-[a-f0-9]{32}\z/ && $dev =~ /\Adev-[a-f0-9]{32}\z/);
check($fp =~ /\A[a-f0-9]{64}\z/ && $pin =~ /\A[a-f0-9]{64}\z/);
check(index(capture('sha256sum',"$home/public"),"$fp ")==0);
sub check_host_pin {
    # Check that the very same SSH key pinned by the SSH client is paired with
    # our expected service. Both inputs are provisioned by the fixture owner.
    my $line=file('/run/host.known');
    $line =~ /\Amoss-fixture ssh-ed25519 ([A-Za-z0-9+\/]{68})\n\z/ or die "invalid host binding\n";
    my ($f,$path)=tempfile(DIR=>$home,UNLINK=>1);
    print $f $1;close $f or die;
    my $blob=capture('base64','-d',$path);
    check(length($blob)==51 && substr($blob,0,19) eq pack('Na11N',11,'ssh-ed25519',32));
    open my $raw,'>',$path or die;print $raw $blob;close $raw or die;
    check(index(capture('sha256sum',$path),"$pin ")==0);
}
my $both='monitor.read,logs.read';
my $local=($mode eq 'local');
my ($in,$out,$pid);
check_host_pin() unless $local;
if ($mode eq '--loopback-ssh') {
    check($port =~ /\A[1-9][0-9]{3,4}\z/ && $port<=65535);
    my $known=$case eq 'bad-host' ? 'untrusted' : 'host';
    my @options=qw(BatchMode=yes StrictHostKeyChecking=yes HostKeyAlias=moss-fixture
        HostKeyAlgorithms=ssh-ed25519 GlobalKnownHostsFile=none UpdateHostKeys=no
        VerifyHostKeyDNS=no IdentitiesOnly=yes IdentityAgent=none ForwardAgent=no
        ClearAllForwardings=yes ControlMaster=no ConnectTimeout=8 LogLevel=QUIET);
    push @options,"UserKnownHostsFile=/run/$known.known";
    my @ssh=('/usr/bin/ssh','-T','-F','none',(map {('-o',$_)} @options),
        '-i',"$home/login",'-p',$port,'-l',"moss-read-$i",'127.0.0.1');
    push @ssh,'command-canary' if $case eq 'command'; # fixed negative test only
    $pid=open2($in,$out,@ssh);
    if ($case eq 'bad-host') {
        check(!defined <$in>); waitpid($pid,0); check($?==255*256);
        print "host-refused\n";exit 0;
    }
} elsif ($mode eq '--pipes') {
    # Test harness provides a private socketpair to a real, separate forced command.
    open $in,'<&=3' or die;open $out,'>&',$in or die;
} elsif ($local) {
    $in=IO::Socket::UNIX->new(Type=>SOCK_STREAM,Peer=>"/run/moss-read-$</device") or die "local IPC\n";
    my (undef,$uid)=unpack 'iII',getsockopt($in,SOL_SOCKET,SO_PEERCRED);
    check(defined($uid) && $uid==0);$out=$in;
} else { die "invalid test transport\n" }
$out->autoflush(1);
sub send_line {print $out $_[0],"\n" or die "device write\n"}
sub receive {
    my $line='';
    while (length($line)<16384) {
        my $n=sysread($in,my $c,1);die "device EOF at line ".(caller)[2]."\n" unless $n;
        $line.=$c;return $line if $c eq "\n";
    }
    die "overlong response\n";
}
sub finish {
    close $out;close $in unless $local;
    if ($pid) {waitpid($pid,0);check($?==0) if $_[0]}
    exit 0;
}
sub failure {
    my $v=receive();check($v =~ /\A\{"error":\{"code":"[a-z_]+"\},"ok":false\}\n\z/);
    print $v;finish(0);
}
if ($case eq 'command') {failure()}
if ($case eq 'oversize') {send_line('x'x2048);failure()}
if ($case eq 'timeout') {print $out '{';failure()}
if ($case eq 'external-uid') {send_line('{"op":"status","seq":1,"instance":"survival","uid":0}');failure()}
if ($case eq 'no-proof') {send_line('{"op":"status","seq":1,"instance":"survival"}');failure()}
if ($case eq 'old-session') {
    my $sid=<STDIN>;chomp $sid;check($sid =~ /\Ases-[a-f0-9]{32}\z/);
    send_line(qq({"op":"resume","sessionId":"$sid"}));failure();
}
my $s=$case eq 'service' ? 'svc-'.('0'x32) : $svc;
my $d=$case eq 'device' ? 'dev-'.('0'x32) : $dev;
send_line(qq({"op":"hello","serviceId":"$s","deviceId":"$d","instance":"survival","actions":"$both","ttl":180}));
if ($case eq 'service' || $case eq 'device') {failure()}
# Deliberately strict subset of JSONL: accept the broker's exact canonical encoding.
# Never search untrusted JSON for a substring to sign. No duplicate or extra fields.
my $challenge=receive();
$challenge =~ /\A\{"data":\{"messageHex":"((?:[a-f0-9]{2}){1,1024})","proofUntil":([1-9][0-9]{0,10}),"stage":"challenge"\},"ok":true\}\n\z/ or die "challenge envelope\n";
my ($msg,$deadline)=(pack('H*',$1),$2);
sub valid {
    my ($m,$now)=@_;
    my @p=split /\n/,$m,-1;
    return 0 unless $local ? (@p==18 && $p[0] eq 'moss-local-read-v1') :
        (@p==19 && $p[0] eq 'moss-ssh-read-v1' && $p[18] eq $pin);
    return 0 unless $p[1] eq $svc && $p[2] eq 'qa' && $p[3] eq $dev && $p[4] eq $fp;
    return 0 unless $p[5] eq '1' && $p[6] eq '1' && $p[7] =~ /\Aconn-[a-f0-9]{32}\z/ && $p[8] =~ /\Areq-[a-f0-9]{32}\z/;
    return 0 unless $p[9] eq 'survival' && $p[10] =~ /\A[a-f0-9]{64}\z/ && $p[11] eq $both && $p[12] eq '180';
    return 0 unless $p[17] =~ /\A[a-f0-9]{64}\z/ && $p[14] eq $deadline;
    for (@p[13..16]) {return 0 unless /\A[1-9][0-9]{0,10}\z/}
    my ($start,$proof,$review,$expires)=@p[13..16];
    return $start<=$now && $now<$proof && $expires<=$start+180 &&
        $proof==($expires<$start+15 ? $expires : $start+15) &&
        $review==($expires<$start+60 ? $expires : $start+60);
}
if ($case eq 'wrong-pin') {
    my @parts=split /\n/,$msg,-1;
    check(@parts==19 && $parts[18] ne $pin && !valid($msg,time));
    $parts[18]=$pin;check(valid(join("\n",@parts),time));
    print "refused-before-sign\n";finish(0);
}
check(valid($msg,time));
my @fields=split /\n/,$msg;
if ($case eq 'verify') {
    for my $n (0..18) {
        my @copy=@fields;
        $copy[$n].= $n==11 ? ',update.deploy' : '!';
        check(!valid(join("\n",@copy),time));
    }
    check(!valid("$msg\n",time) && !valid($msg,$deadline));
}
my $sig;
if ($case eq 'replay') {
    $sig=file("$home/previous");check($sig =~ /\A[0-9a-f]{128}\z/);
} else {
    check(valid($msg,time));
    $sig=sign_bytes($msg);
    if ($case eq 'save') {open my $f,'>',"$home/previous" or die; print $f $sig;close $f or die;}
}
send_line(qq({"op":"proof","signature":"$sig"}));
if ($case eq 'replay') {failure()}
my $r=$fields[8];my $review=$fields[15];
my $pending=receive();
check($pending eq qq({"data":{"requestId":"$r","reviewUntil":$review,"stage":"pending"},"ok":true}\n));
print $pending;
# The test driver can request negative cases, but cannot set an address or key.
my $active=0;
while (my $control=<STDIN>) {
    chomp $control;
    if ($control eq 'close') {finish($active)}
    if ($control eq 'self') {send_line(qq({"op":"approve","request":"$r"}));failure()}
    if ($control eq 'early') {send_line('{"op":"status","instance":"survival","seq":1}');failure()}
    if ($control eq 'reject') {failure()}
    if ($control eq 'active') {
        my $v=receive();
        my $extra=$local ? '' : '"entry":"sshReadOnly",';
        my $host=$local ? '' : qq("hostKeySha256":"$pin",);
        $v =~ /\A\{"data":\{"actions":"(monitor\.read(?:,logs\.read)?)",\Q$extra\E"expiresAt":([1-9][0-9]{0,10}),\Q$host\E"instance":"survival","requestId":"\Q$r\E","sessionId":"ses-[0-9a-f]{32}","stage":"active"\},"ok":true\}\n\z/ or die "active envelope\n";
        check(!$active && time<$2 && $2<=$fields[16]);$active=1;print $v;next;
    }
    check($active && $control =~ /\A(status|logs) ([1-9][0-9]?) (survival|creative)\z/);
    my ($op,$seq,$target)=($1,$2,$3);
    my $last=$op eq 'logs' ? ',"last":2' : '';
    send_line(qq({"op":"$op","seq":$seq,"instance":"$target"$last}));
    my $v=receive();
    check(index($v,$sig)<0 && index($v,'private-canary')<0 && index($v,'messageHex')<0);
    check($v =~ /"seq":$seq\}/ || $v =~ /\A\{"error":\{"code":"[a-z_]+"\},"ok":false\}\n\z/);
    print $v;
}
finish(0);
