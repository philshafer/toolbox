#
# Install symlinks to toolbox
#

DESTDIR=${HOME}/bin
BASELINK=${DESTDIR}/.toolbox
REPODIR=`pwd`

all: base-link bin-files tools

base-link: ${BASELINK}

${BASELINK}:
	ln -s ${REPODIR} ${BASELINK}

# DEB="set -x;"
DEB=@

# FORCE=.
FORCE=

bin-files:
	${DEB} for file in `cd bin; find . -type f`; do \
	    base=`basename $$file` ; \
	    if [ -L ${DESTDIR}/$$base -a -z "${FORCE}" ]; then \
		old=`readlink ${DESTDIR}/$$base`; \
		if [ "$$old" != .toolbox/bin/$$base ]; then \
		    echo "[ $$base is another link: $$old ]"; \
		fi ; \
	    elif [ -f ${DESTDIR}/$$base -a -z "${FORCE}" ]; then \
		echo "[ $$base is a file ]"; \
	    else \
		echo "+ $$base" ; \
		ln -s -f .toolbox/bin/$$base ${DESTDIR}/$$base; \
	    fi ; \
	done

INSTALL_TOOLS = \
    install-bonnie \
    install-claude-rules \
    install-claude-sandbox \
    install-localedump \
    install-memdump \
    install-title \
    install-ytplay

tools:  ${INSTALL_TOOLS}

#
# Remove attributes
remove-attr:
	@echo before:
	xattr ${FILE}
	xattr -d com.apple.provenance ${FILE}
	@echo after:
	xattr ${FILE}

# Things that needs symlinks

install-bonnie: ${DESTDIR}/bonnie-log
${DESTDIR}/bonnie-log: bonnie/bonnie-log.py ${FORCE}
	ln -s -f .toolbox/bonnie/bonnie-log.py ${DESTDIR}/bonnie-log

install-claude-rules:
	mkdir -p ~/.claude
	ln -s ${REPODIR}/claude-rules ~/.claude/rules


CSB = claude-sandbox
install-claude-sandbox: ${DESTDIR}/${CSB}
${DESTDIR}/${CSB}: ${CSB}/${CSB}.pl ${FORCE}
	ln -s -f .toolbox/${CSB}/${CSB}.pl ${DESTDIR}/${CSB}

install-ytplay: ${DESTDIR}/ytplay
${DESTDIR}/ytplay: ytplay/ytplay.sh ${FORCE}
	ln -s -f .toolbox/ytplay/ytplay.sh ${DESTDIR}/ytplay

## Things that need compiled

install-memdump: ${DESTDIR}/memdump
${DESTDIR}/memdump: memdump/memdump.c ${FORCE}
	cc -O -DMAIN -o ${DESTDIR}/memdump memdump/memdump.c

install-localedump: ${DESTDIR}/localedump
${DESTDIR}/localedump: localedump/localedump.c ${FORCE}
	cc -O -o ${DESTDIR}/localedump localedump/localedump.c

install-title: ${DESTDIR}/title
${DESTDIR}/title: title/title.c ${FORCE}
	cc -O -o ${DESTDIR}/title title/title.c

CONFIG_DIR = ~/.config

install-render-config:
	${MKDIR} -p ${CONFIG_DIR}/galleria
	ln -s -f ${REPODIR} ${CONFIG_DIR}/.toolbox
	ln -s -f ../.toolbox/galleria/render.conf ${CONFIG_DIR}/galleria/

GPORT = 8800
GDIR = .

run-galleria:
	cd galleria ; cargo run -- --dir ${GDIR} --port ${GPORT}

run-angel:
	cd angel ; cargo run -- --local-only

