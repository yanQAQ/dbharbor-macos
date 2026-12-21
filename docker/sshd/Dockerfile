# DBHarbor 测试用的 SSH 服务器（跳板机 / 隧道入口）。
# 只给集成测试用：固定账号 dbharbor，主机密钥在容器首次启动时生成。
# SSH 密码不在镜像里写死：由 scripts/db-fixtures.sh 构建时传入（不传就构建失败），
# 这样密码只在那份脚本里有一份。
ARG APK_MIRROR=mirrors.ustc.edu.cn
FROM alpine:3.21
# FROM 之前声明的 ARG 在 FROM 之后不可用，这里要重新声明一次
ARG APK_MIRROR
ARG SSH_PASSWORD
# 国内网络下 dl-cdn 经常不通，默认换中科大镜像；CI 里传 --build-arg APK_MIRROR=dl-cdn.alpinelinux.org
RUN test -n "$SSH_PASSWORD" \
 && sed -i "s#dl-cdn.alpinelinux.org#${APK_MIRROR}#g" /etc/apk/repositories \
 && apk add --no-cache openssh-server \
 && adduser -D -s /bin/sh dbharbor \
 && echo "dbharbor:${SSH_PASSWORD}" | chpasswd \
 && install -d -m 700 -o dbharbor -g dbharbor /home/dbharbor/.ssh \
 && install -d -m 755 /run/sshd
# Alpine 自带的 sshd_config 把 AllowTcpForwarding 设成了 no；sshd_config.d 里的设置先生效
RUN printf '%s\n' \
      'AllowTcpForwarding yes' \
      'PermitOpen any' \
      'GatewayPorts no' \
      'PasswordAuthentication yes' \
      'PubkeyAuthentication yes' \
      > /etc/ssh/sshd_config.d/dbharbor.conf
COPY authorized_keys /home/dbharbor/.ssh/authorized_keys
RUN chmod 600 /home/dbharbor/.ssh/authorized_keys \
 && chown dbharbor:dbharbor /home/dbharbor/.ssh/authorized_keys
# 每个容器各自生成主机密钥，指纹在 up 的时候读取
CMD ["sh", "-c", "ssh-keygen -A >/dev/null && exec /usr/sbin/sshd -D -e"]
