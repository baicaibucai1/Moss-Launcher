#!/usr/bin/perl
# Only the mount/PID/network sandbox in test-drill.sh may launch this fixture.
use strict;
use warnings;
use File::Temp qw(tempfile);
use IO::Socket::UNIX;
use IO::Select;
use Socket qw(SOCK_STREAM SOL_SOCKET SO_PEERCRED);
$|=1;
sub check {die 'drill assertion at line '.(caller)[2]."\n" unless $_[0]}
sub file {open my $f,'<',$_[0] or die "fixture read\n";local $/;return scalar <$f>}
sub write_file {open my $f,'>',$_[0] or die "fixture write\n";print $f $_[1];close $f or die "fixture close\n"}
sub field {$_[0] =~ /"\Q$_[1]\E":"([a-z0-9_-]+)"/ or die 'missing field at line '.(caller)[2]."\n";return $1}
sub capture {
    my $ok=shift;
    open my $p,'-|',@_ or die "fixture command\n";
    local $/;my $body=<$p>;close $p;
    die 'unexpected command status at line '.(caller)[2]."\n" unless $?==($ok ? 0 : 256);
    return $body;
}
my $ctl='/run/mossctl';my $root='/var/lib/moss-control-drill';my $snap="$root/tasks.json";
my $identity='/var/lib/moss-control-auth/state.json';my $config='/etc/moss-control/config.json';
my $role=shift // '';
check($0 eq '/run/test-drill.pl' && $<==$>);
my $mounts=file('/proc/self/mountinfo');
for my $dir (qw(/run /etc /var/lib /tmp /var/log /root /home)) {
    check($mounts =~ m{^\d+ \d+ \d+:\d+ / \Q$dir\E .* - tmpfs }m);
}
for my $dir (qw(survival creative)) {
    check($mounts =~ m{^\d+ \d+ \d+:\d+ /\Q$dir\E /var/lib/\Q$dir\E ro,.* - tmpfs }m);
}
sub device {
    my ($case,$key,$expiry)=@_;
    my $uid=$<;my $i=$uid-51000;my $home="/run/client-$i";
    check(($i==1 || $i==2) && !-r $identity && !-r $snap && !-r $config);
    my $dir="/run/moss-drill-$uid";
    check(!-e "$dir/owner" && !-e "/run/moss-read-$uid/device" && !-e "/run/moss-ssh-read-$uid/device");
    my $s=IO::Socket::UNIX->new(Type=>SOCK_STREAM,Peer=>"$dir/device") or die "device connect\n";
    my (undef,$owner)=unpack 'iII',getsockopt($s,SOL_SOCKET,SO_PEERCRED);
    check(defined($owner) && $owner==0);$s->autoflush(1);
    my ($service,$dev,$fp)=split /\n/,file("/run/trust-$i");
    my $candidate=$case eq 'conflict' ? 'demo-b' : 'demo-a';
    my $instance=$case eq 'cross' ? 'creative' : 'survival';
    my $line=qq({"op":"propose","serviceId":"$service","deviceId":"$dev","instance":"$instance","channel":"sandbox","candidate":"$candidate","expiresAt":$expiry,"idempotencyKey":"$key"});
    $line =~ s/"instance":"survival",// if $case eq 'missing';
    $line =~ s/demo-a/..\/private-canary/ if $case eq 'path';
    $line=qq({"op":"approve","role":"owner"}) if $case eq 'self';
    $line=qq({"op":"proof","signature":"old"}) if $case eq 'read';
    print $s "$line\n";
    my $challenge=<$s>;check(defined $challenge);
    if ($challenge =~ /"ok":false/) {print $challenge;return}
    # This fixture accepts only our server's exact compact challenge encoding.
    $challenge =~ /\A\{"data":\{"messageHex":"([a-f0-9]+)","proofUntil":([1-9][0-9]*)\,"stage":"challenge"\},"ok":true\}\n\z/ or die "challenge format\n";
    my ($hex,$until)=($1,$2);check(length($hex)%2==0);
    my $msg=pack 'H*',$hex;my @p=split /\n/,$msg,-1;
    check(@p==18 && $p[0] eq 'moss-local-update-drill-v1' && $p[1] eq $service && $p[2] eq 'qa' && $p[3] eq $dev && $p[4] eq $fp);
    check($p[5] =~ /\A[1-9][0-9]*\z/ && $p[6] eq '1' && $p[7] eq "$uid" && $p[8] eq 'update.request');
    check($p[9] eq $instance && $p[10] eq 'sandbox' && $p[11] eq $candidate && $p[12] eq $key && $p[13] eq "$expiry");
    check($p[14] =~ /\A[0-9a-f]{64}\z/ && $p[15] =~ /\A[1-9][0-9]*\z/ && $p[16] eq $until && $p[17] =~ /\A[0-9a-f]{64}\z/);
    check($p[15]<=time && time<$until && $until==($p[15]+15<$expiry ? $p[15]+15 : $expiry));
    if ($case eq 'disconnect') {return}
    my $sig;
    if ($case eq 'replay') {$sig=file("$home/previous")} else {
        my ($f,$path)=tempfile(DIR=>$home,UNLINK=>1);
        print $f $msg;close $f or die;
        $sig=unpack 'H*',capture(1,'openssl','pkeyutl','-sign','-rawin','-inkey',"$home/key",'-in',$path);
        check(length($sig)==128);
        write_file("$home/previous",$sig) if $case eq 'first';
    }
    print $s qq({"op":"prove","signature":"$sig"}\n);
    my $receipt=<$s>;check(defined $receipt && index($receipt,$sig)<0 && $receipt !~ /"(?:plan|digest|decision)"/);
    print $receipt;
}
if ($role eq 'device') {device(@ARGV);exit 0}
check($role eq 'owner' && $<==0 && -d '/run/qa' && -f '/run/qa/policy');
my $guard=IO::Socket::UNIX->new(Type=>SOCK_STREAM,Local=>'/run/moss-control.sock',Listen=>8) or die "dispatch guard\n";
my $watch=IO::Select->new($guard);
sub clean {
    check(!$watch->can_read(0));
    check($_[0] !~ /(?:private-canary|\/var\/|\/run\/|\/etc\/|messageHex|signature|secret|OPENSSL_CONF|PRIVATE KEY)/);
}
sub auth {
    my ($ok,@cmd)=@_;
    my $body=capture($ok,$ctl,'auth',@cmd,'--json');clean($body);
    check($body =~ ($ok ? qr/"ok":true/ : qr/"ok":false/));return $body;
}
sub drill {my $ok=shift;return auth($ok,'drill',@_)}
sub rejected {my $code=shift;check(field(drill(0,@_),'code') eq $code)}
sub drop_uid {my $uid=shift;return ('setpriv','--no-new-privs','--clear-groups',"--reuid=$uid","--regid=$uid")}
sub spawn {
    my ($name,@cmd)=@_;
    my $pid=fork();die "fork\n" unless defined $pid;
    if (!$pid) {
        open STDOUT,'>',"qa/$name" or die;open STDERR,'>>','qa/stderr' or die;
        exec $ctl,'auth','drill',@cmd,'--json' or die;
    }
    return $pid;
}
my $expiry=time+800;
sub submit {
    my ($case,$number,$error,$until)=@_;$until //= $expiry;
    my $uid=$case eq 'readonly' ? 51002 : 51001;
    my $dir="/run/moss-drill-$uid";my $path="$dir/device";
    my $pid=spawn('serve','serve',$uid);
    for (1..500) {last if -S $path && ((stat $dir)[2]&07777)==0711;select undef,undef,undef,0.01}
    check(-S $path && (stat $path)[4]==$uid && ((stat $path)[2]&07777)==0600);
    my $v=capture(1,drop_uid($uid),'perl',$0,'device',$case,sprintf('%032x',$number),$until);
    waitpid($pid,0);check($?==($error ? 256 : 0));
    check(!-e $dir);clean($v);clean(file('qa/serve'));clean(file('qa/stderr'));
    if ($error) {check(field(file('qa/serve'),'code') eq $error);check(field($v,'code') eq $error) unless $case eq 'disconnect';return}
    check($v =~ /"ok":true/ && $v =~ /"deployed":false/);return field($v,'taskId');
}
sub review {
    my $id=shift;my $view=drill(1,'show',$id);
    check($view =~ /"changes":\["rules"\]/ && $view =~ /"action":"update.request"/ && $view =~ /"drillOnly":true/);
    for my $field (qw(mapping baselineSha256 candidateSha256 digest)) {check(field($view,$field) =~ /^[0-9a-f]{64}$/)}
    return field($view,'digest');
}
sub approved {my $id=submit('normal',@_);my $digest=review($id);drill(1,'approve',$id,$digest);return ($id,$digest)}
sub phase {check(field(drill(1,'status',$_[0]),'phase') eq $_[1])}
rejected('state_unavailable','list');drill(1,'init');rejected('already_initialized','init');
check(((stat $root)[2]&07777)==0700);
for my $name (qw(lock tasks.json baseline.json demo-a.json demo-b.json)) {
    my @s=stat "$root/$name";check(@s && $s[4]==0 && $s[3]==1 && ($s[2]&07777)==0600);
}
rejected('invalid_uid','serve',0);rejected('agent_restricted','serve',53004);
for my $uid (51001,51002,53004) {
    my $body=capture(0,drop_uid($uid),$ctl,'auth','drill','approve','task','digest','--json');
    check(field($body,'code') eq 'access_denied');
}
my $auth_before=file($identity);
for my $case (qw(self missing path read)) {submit($case,1,'invalid_request')}
submit('readonly',1,'access_denied');submit('cross',1,'access_denied');submit('disconnect',1,'disconnected');
check(drill(1,'list') =~ /"data":\[\]/);
print "PASS separate UID and protocol, no self-approval, cross-instance, read-only, missing and path rejection\n";
my $id=submit('first',1);phase($id,'awaiting_approval');
submit('replay',1,'invalid_proof');check(submit('normal',1) eq $id);submit('conflict',1,'idempotency_conflict');
rejected('review_required','approve',$id,'0'x64);my $digest=review($id);
rejected('review_required','approve',$id,'0'x64);
print "PASS disconnected owner lookup, one-shot signature, identical retry, conflict and mandatory review\n";
my @pids=map {spawn("decision$_",'approve',$id,$digest)} 1,2;
my @rc=sort {$a<=>$b} map {waitpid($_,0);$?} @pids;check($rc[0]==0 && $rc[1]==256);
check((file('qa/decision1').file('qa/decision2')) =~ /"code":"invalid_stage"/);
phase($id,'approved');my $done=drill(1,'check',$id,$digest);
check($done =~ /"deployed":false/ && $done =~ /"result":"演练完成，未部署"/);
phase($id,'completed');rejected('already_consumed','check',$id,$digest);
print "PASS concurrent independent approval, restart recovery and a single completed dry check\n";
$id=submit('normal',2);drill(1,'reject',$id,review($id));phase($id,'denied');
($id,$digest)=approved(3);drill(1,'cancel',$id);phase($id,'cancelled');rejected('invalid_stage','check',$id,$digest);
my $until=time+3;($id,$digest)=approved(4,undef,$until);sleep 1 while time<$until;
rejected('task_expired','check',$id,$digest);phase($id,'expired');
print "PASS denial, cancellation and expiry after approval\n";
my $n=4;
for my $path ("$root/demo-a.json","$root/baseline.json",$config) {
    ($id,$digest)=approved(++$n);
    my $saved=file($path);my $changed=$saved;
    if ($path eq $config) {$changed =~ s/25565/25575/} else {$changed =~ s/"assets":1/"assets":3/}
    check($saved ne $changed);write_file($path,$changed);
    rejected('task_invalidated','check',$id,$digest);write_file($path,$saved);
    rejected('task_invalidated','check',$id,$digest);
}
print "PASS candidate, baseline and instance replacement permanently invalidate approval\n";
($id,$digest)=approved(++$n);
my $before=file($snap);
system('mount','--bind',$root,$root)==0 or die "private bind\n";
system('mount','-o','remount,bind,ro',$root)==0 or die "read-only bind\n";
rejected('commit_failed','check',$id,$digest);check(file($snap) eq $before);
system('umount',$root)==0 or die "private unmount\n";
phase($id,'approved');drill(1,'cancel',$id);
chmod 0644,$snap or die;rejected('unsafe_state','list');chmod 0600,$snap or die;
my $raw=file($snap);my $bad=$raw;$bad =~ s/"rules":2/"rules":9/;check($bad ne $raw);
write_file($snap,$bad);rejected('state_invalid','list');write_file($snap,$raw);
check(file($identity) eq $auth_before);
print "PASS real write failure before consumption, unsafe mode, corrupt ledger and untouched P2A store\n";
($id,$digest)=approved(++$n);
auth(1,'principals','disable','qa');auth(1,'principals','reauthorize','qa','survival','monitor.read,update.request',time+1800);
rejected('task_invalidated','check',$id,$digest);
($id,$digest)=approved(++$n);my (undef,$device)=split /\n/,file('/run/trust-1');
my $audit=file($snap);clean($audit);
for my $op (qw(submit show approve reject cancel expired revoked consumed check invalidated)) {
    check(index($audit,"moss.auth.drill.$op")>=0);
}
my $original=$n;
submit('normal',++$n) while $n<128;
submit('normal',129,'task_capacity');check(submit('normal',$original) eq $id);
my $list=drill(1,'list');check(scalar(()=$list =~ /"taskId":/g)==128);
print "PASS 128 signed tasks, overflow denied, original key preserved at capacity\n";
auth(1,'devices','revoke',$device);rejected('task_invalidated','check',$id,$digest);
submit('normal',++$n,'device_revoked');
$list=drill(1,'list');check($list !~ /"phase":"(?:approved|awaiting_approval)"/);
my $final=file($snap);clean($final);check(scalar(()=$final =~ /"event":/g)==256);
print "PASS revoke and immediate regrant, device revocation, redacted audit and zero worker connections\n";
